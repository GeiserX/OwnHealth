//! Printed values, ranges and flags (`normalize/_text.py`, ingestion.md 8.1, 8.4, 8.5). The locale
//! decides separators.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

pub use ownhealth_core::titre::{ParsedTitre, is_meaningful_text, normalize_comparator, parse_titre};

use crate::RefRange;
use crate::tables::{fold, strip_chars};

// All invocations use fixed patterns defined in this module.
macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new(&$pat).expect("static regex"));
    };
}

// UCUM count-per-volume codes: 10*3/uL, /uL, /mm3 (8.1: only these read 1.200 as 1200)
re!(COUNT, r"^(?:10\*\d+)?/(?:u|m|n)?L$|^/mm3$|^10\*\d+/(?:u|m|n)?L$");
re!(NUMBER_CHARS, r"[\s' ]");
re!(NUMBER, r"^(?:[+-]?(?:\d[\d.,]*|[.,]\d+))$");
re!(FLAG_TAIL, r"\s*(?:\*+|[↑↓]|\([hl+-]\)|\b[hl]\b)\s*$");
re!(
    LOOKS_LIKE_RANGE,
    r"^(?:\s*[+-]?\d[\d.,]*\s*(?:-|–|—|a|to|bis)\s*\d[\d.,]*\s*)$"
);
re!(ENTRY_SPLIT, r"[;\n|]");

fn split_result_annotation(printed: &str) -> Option<(&str, &str)> {
    let (base, note) = printed.trim().strip_suffix(')')?.rsplit_once('(')?;
    let note = note.trim();
    // A ratio in parentheses belongs to the result. It must pass the titre parser.
    let ratio = note.contains(['/', '∶', ':']) && !note.chars().any(char::is_alphabetic);
    (!note.is_empty() && !note.contains(')') && !ratio).then_some((base.trim_end(), note))
}

re!(PATTERN_CODE, r"^(?:ac-[0-9]+|rs-7)$");

fn is_pattern(printed: &str) -> bool {
    let pattern = printed.strip_prefix("patron ").unwrap_or(printed);
    matches!(
        pattern,
        "moteado" | "homogeneo" | "nucleolar" | "centromerico" | "citoplasmatico"
    ) || PATTERN_CODE.is_match(pattern)
}

/// The ICAP groups for the unqualified pattern names recognized here.
fn pattern_name_matches_code(name: &str, code: &str) -> bool {
    match name {
        "homogeneo" => code == "ac-1",
        // ICAP lists AC-30 as fine speckled with mitotic plate and AC-31 as myriad discrete speckled.
        // https://anapatterns.org/view_pattern.php?pattern=30
        // https://www.anapatterns.org/view_pattern.php?pattern=31
        "moteado" => matches!(code, "ac-2" | "ac-4" | "ac-5" | "ac-30" | "ac-31"),
        "centromerico" => code == "ac-3",
        "nucleolar" => matches!(code, "ac-8" | "ac-9" | "ac-10"),
        "citoplasmatico" => matches!(
            code,
            "ac-15" | "ac-16" | "ac-17" | "ac-18" | "ac-19" | "ac-20" | "ac-21" | "ac-22" | "ac-23"
        ),
        _ => false,
    }
}

fn annotated_result(printed: &str) -> Option<(&str, &str)> {
    let (base, note) = split_result_annotation(printed)?;
    let folded_base = fold(base);
    let valid = is_pattern(&fold(note))
        && (text_code(&folded_base).is_some() || parse_titre(base).is_some() || is_pattern(&folded_base));
    valid.then_some((base, note))
}

fn unannotated_result(printed: &str) -> &str {
    annotated_result(printed).map_or(printed, |(base, _)| base)
}

/// The titre a printed result reads as, with any recognized annotation after it (`1/320 (AC-4)`)
/// and a flag tail removed: value parsing and unit checks read a titre through this one rule.
pub fn printed_titre(printed: &str) -> Option<ParsedTitre> {
    let folded = fold(printed);
    let unflagged = FLAG_TAIL.replace_all(&folded, "");
    parse_titre(unannotated_result(unflagged.trim()))
}

/// Printed results that carry information beyond a bare qualitative code.
pub(crate) fn is_literal_result(printed: &str) -> bool {
    let folded = fold(printed);
    let unflagged = FLAG_TAIL.replace_all(&folded, "");
    parse_titre(printed).is_some() || is_pattern(&unflagged) || annotated_result(&unflagged).is_some()
}

/// A recognized parenthesized pattern following a qualitative result or a titre.
pub fn result_annotation(printed: &str) -> Option<&str> {
    annotated_result(printed).map(|(_, note)| note)
}

pub(crate) fn annotation_disagrees(printed: &str, code: Option<&str>) -> bool {
    let folded = fold(printed);
    let unflagged = FLAG_TAIL.replace_all(&folded, "");
    let Some((base, pattern)) = annotated_result(&unflagged) else {
        return false;
    };
    let pattern = pattern.strip_prefix("patron ").unwrap_or(pattern);
    if is_pattern(base) {
        let base = base.strip_prefix("patron ").unwrap_or(base);
        return base != pattern
            && !pattern_name_matches_code(base, pattern)
            && !pattern_name_matches_code(pattern, base);
    }
    let code = code.or_else(|| {
        let titre = parse_titre(base)?;
        // Without a result word, check the pattern against the reported dilution.
        Some(titre.label.unwrap_or(match titre.comparator {
            Some("<" | "<=") => "negative",
            _ => "positive",
        }))
    });
    code.is_some_and(|code| (is_negative_code(code) && pattern != "ac-0") || (code == "positive" && pattern == "ac-0"))
}

pub(crate) fn annotation_interpretation(printed: &str, code: &str) -> Option<&'static str> {
    annotated_result(printed)?;
    match code {
        "negative" | "not_detected" => Some("N"),
        "positive" => Some("A"),
        _ => None,
    }
}

/// A limit written in words. A phrase that starts with another one comes first.
const COMPARATOR_WORDS: [(&str, &str); 37] = [
    ("inferior o igual a", "<="),
    ("inferior a", "<"),
    ("menor o igual a", "<="),
    ("menor o igual que", "<="),
    ("menor de", "<"),
    ("menor que", "<"),
    ("menor a", "<"),
    ("menos de", "<"),
    ("superior o igual a", ">="),
    ("superior a", ">"),
    ("mayor o igual a", ">="),
    ("mayor o igual que", ">="),
    ("mayor de", ">"),
    ("mayor que", ">"),
    ("mayor a", ">"),
    ("mas de", ">"),
    ("kleiner oder gleich", "<="),
    ("kleiner als", "<"),
    ("grosser oder gleich", ">="),
    ("grosser als", ">"),
    ("inferieur ou egal a", "<="),
    ("inferieur a", "<"),
    ("superieur ou egal a", ">="),
    ("superieur a", ">"),
    ("less than or equal to", "<="),
    ("less than", "<"),
    ("lower than", "<"),
    ("below", "<"),
    ("under", "<"),
    ("greater than or equal to", ">="),
    ("greater than", ">"),
    ("higher than", ">"),
    ("more than", ">"),
    ("above", ">"),
    ("over", ">"),
    ("moins de", "<"),
    ("plus de", ">"),
];

/// The limit a folded text starts with when it is written in words ("inferior a 0,5"): its
/// comparator and the text after it. The table reader keeps these words with their number.
pub fn written_comparator(folded: &str) -> Option<(&'static str, &str)> {
    COMPARATOR_WORDS.iter().find_map(|(words, cmp)| {
        let rest = folded.strip_prefix(words)?;
        (!rest.starts_with(char::is_alphabetic)).then_some((*cmp, rest))
    })
}

/// Whether a folded text ends in a written limit of two or more words with no number after it ("no
/// inferior a"). One word alone, such as "above", can be the lab's own flag.
pub fn ends_in_written_limit(folded: &str) -> bool {
    COMPARATOR_WORDS.iter().any(|(words, _)| {
        words.contains(' ')
            && folded
                .strip_suffix(words)
                .is_some_and(|before| !before.ends_with(char::is_alphabetic))
    })
}

use ownhealth_core::titre::manual_text_code;
pub use ownhealth_core::titre::qualitative_code as text_code;

/// HL7 ObservationInterpretation (N or A) for a titre value against a titre or qualitative range.
/// Higher dilution denominator means higher antibody concentration (`1/160` > `1/80`).
pub fn interpret_titre(printed_value: &str, printed_range: &str) -> Option<&'static str> {
    interpret_titre_with_code(printed_value, printed_range, None)
}

pub(crate) fn interpret_titre_with_code(
    printed_value: &str,
    printed_range: &str,
    expected_code: Option<&str>,
) -> Option<&'static str> {
    // read by the one titre rule, so `1/320 (AC-4) H` is the titre 1/320
    let v = printed_titre(printed_value)?;
    let (v_cmp, v_den) = (v.comparator, v.denominator);
    if let Some(expected) = expected_code.or_else(|| manual_text_code(printed_range)) {
        if let Some(label) = v.label {
            return Some(if same_text_code(label, expected) { "N" } else { "A" });
        }
        return match v_cmp {
            Some("<" | "<=") => None,
            _ => is_negative_code(expected).then_some("A"),
        };
    }
    if let Some(r) = range_titre(printed_range) {
        // A positive cutoff may have an indeterminate band below it.
        if r.label == Some("positive") {
            return None;
        }
        let (r_cmp, r_den) = (r.comparator, r.denominator);
        if matches!(r_cmp, Some("<" | "<=") | None) {
            let hi_inclusive = matches!(r_cmp, Some("<=") | None);
            return match v_cmp {
                Some("<") => (v_den <= r_den).then_some("N"),
                Some("<=") => (v_den < r_den || (v_den == r_den && hi_inclusive)).then_some("N"),
                Some(">") => (v_den >= r_den || (v_den == r_den && !hi_inclusive)).then_some("A"),
                Some(">=") => (v_den > r_den || (v_den == r_den && !hi_inclusive)).then_some("A"),
                None => {
                    let in_range = v_den < r_den || (v_den == r_den && hi_inclusive);
                    Some(if in_range { "N" } else { "A" })
                }
                _ => None,
            };
        }
        if matches!(r_cmp, Some(">" | ">=")) {
            let lo_inclusive = r_cmp == Some(">=");
            return match v_cmp {
                Some(">") => (v_den >= r_den).then_some("N"),
                Some(">=") => (v_den > r_den || (v_den == r_den && lo_inclusive)).then_some("N"),
                Some("<") => (v_den <= r_den).then_some("A"),
                Some("<=") => (v_den < r_den || (v_den == r_den && !lo_inclusive)).then_some("A"),
                None => {
                    let in_range = v_den > r_den || (v_den == r_den && lo_inclusive);
                    Some(if in_range { "N" } else { "A" })
                }
                _ => None,
            };
        }
    }
    None
}

/// Authoritative exact decimal parser for hand-entered values and bounds.
/// Never applies lab-report thousands-separator heuristics: a single `.` or `,` is always
/// the decimal mark, multiple separators are rejected, and values outside `Decimal` precision
/// (such as 30-digit integers) are rejected.
pub fn parse_manual_decimal(raw: &str) -> Option<Decimal> {
    let trimmed = raw.trim().replace('−', "-");
    if trimmed.is_empty() {
        return None;
    }
    let (sign, rest) = match trimmed.strip_prefix('-') {
        Some(r) => ("-", r),
        None => match trimmed.strip_prefix('+') {
            Some(r) => ("", r),
            None => ("", trimmed.as_str()),
        },
    };
    if rest.is_empty() {
        return None;
    }
    let mut sep_count = 0usize;
    let mut digit_count = 0usize;
    let mut normalized = String::with_capacity(rest.len());
    for c in rest.chars() {
        if c.is_ascii_digit() {
            digit_count += 1;
            normalized.push(c);
        } else if c == '.' || c == ',' {
            sep_count += 1;
            if sep_count > 1 {
                return None;
            }
            normalized.push('.');
        } else {
            return None;
        }
    }
    if digit_count == 0 {
        return None;
    }
    py_decimal(&format!("{sign}{normalized}"))
}

/// The known result (`negative`, `positive` ...) a text value reads as, from the columns every
/// writer stores: its stored code when that reads as a known result (`negative`, `Negativo`), else
/// the result its printed value reads as (a FHIR `valueString`, or a coded concept whose code is
/// not a result word). None for a number, or when neither reads as a known result.
pub fn known_text_code(value_code: Option<&str>, value: Option<Decimal>, printed: Option<&str>) -> Option<String> {
    if value.is_some() {
        return None;
    }
    let known = |s: &str| {
        let f = fold(s);
        text_code(strip_chars(&f, "() ")).map(String::from)
    };
    value_code
        .and_then(known)
        .or_else(|| printed.and_then(|p| parse_value(p, "en", None).text_code.map(String::from)))
}

/// The result code a text value is judged on: the known result it reads as
/// ([`known_text_code`]), else its stored code as it is. Import, corrections and rederive all judge
/// through this, so a text result is judged the same whoever stored it. A number is never judged
/// by a text code, so a number judges on no code.
pub fn judged_text_code(value_code: Option<&str>, value: Option<Decimal>, printed: Option<&str>) -> Option<String> {
    if value.is_some() {
        return None;
    }
    known_text_code(value_code, value, printed).or_else(|| value_code.map(String::from))
}

fn same_text_code(a: &str, b: &str) -> bool {
    a == b || (is_negative_code(a) && is_negative_code(b))
}

fn is_negative_code(c: &str) -> bool {
    c == "negative" || c == "not_detected"
}

pub fn is_count_unit(ucum: Option<&str>) -> bool {
    ucum.is_some_and(|u| !u.is_empty() && COUNT.is_match(u))
}

/// Python's `repr()` of a str.
pub fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !py_printable(c) => {
                let n = c as u32;
                if n <= 0xff {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n <= 0xffff {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `str.isprintable()` for one character: not a control, format, separator (other than space),
/// surrogate or private-use character.
fn py_printable(c: char) -> bool {
    let n = c as u32;
    if c == ' ' {
        return true;
    }
    !(n < 0x20
        || (0x7f..=0xa0).contains(&n)
        || n == 0xad
        || n == 0x1680
        || (0x2000..=0x200f).contains(&n)
        || (0x2028..=0x202f).contains(&n)
        || (0x205f..=0x2064).contains(&n)
        || (0x2066..=0x206f).contains(&n)
        || n == 0x3000
        || n == 0xfeff
        || (0xe000..=0xf8ff).contains(&n)
        || (0xfff9..=0xfffb).contains(&n)
        || n >= 0xf0000)
}

fn grouped(s: &str, sep: char) -> bool {
    let parts: Vec<&str> = s.split(sep).collect();
    let first = parts[0].chars().count();
    (1..=3).contains(&first)
        && parts[0].bytes().any(|digit| digit != b'0')
        && parts[1..].iter().all(|p| p.chars().count() == 3)
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(char::is_numeric))
}

/// One printed number with the locale's separators -> (value, reason). Reason is a review code.
pub fn parse_number(token: &str, locale: &str, count_unit: bool) -> (Option<Decimal>, Option<&'static str>) {
    let t = NUMBER_CHARS.replace_all(token, "");
    if !NUMBER.is_match(&t) {
        return (None, None);
    }
    let mut t: &str = &t;
    let mut sign = "";
    if t.starts_with('+') || t.starts_with('-') {
        (sign, t) = t.split_at(1);
    }
    let mut reason = None;
    let body: String;
    if t.contains('.') && t.contains(',') {
        let dec = if t.rfind('.') > t.rfind(',') { '.' } else { ',' };
        let grp = if dec == '.' { ',' } else { '.' };
        let Some((head, tail)) = t.rsplit_once(dec) else {
            return (None, Some("suspect_separator"));
        };
        if !grouped(head, grp) {
            return (None, Some("suspect_separator"));
        }
        body = format!("{}.{}", head.replace(grp, ""), tail);
    } else if t.contains('.') || t.contains(',') {
        let sep = if t.contains(',') { ',' } else { '.' };
        let decimal_sep = if locale == "en" { '.' } else { ',' };
        if t.matches(sep).count() > 1 {
            if !grouped(t, sep) {
                return (None, Some("suspect_separator"));
            }
            body = t.replace(sep, ""); // 1.234.567: only a grouping reading exists
        } else if sep == decimal_sep || !grouped(t, sep) {
            body = t.replace(sep, ".");
        } else if count_unit || locale == "en" {
            body = t.replace(sep, ""); // 6.800 /µL in an es report is 6800; 1,200 in an en report is 1200
        } else {
            reason = Some("ambiguous_separator"); // 1.200 mg/dL in an es report: 1.2 or 1200?
            body = t.replace(sep, ".");
        }
    } else {
        body = t.to_string();
    }
    match py_decimal(&format!("{sign}{body}")) {
        Some(d) => (Some(d), reason),
        None => (None, Some("suspect_separator")),
    }
}

/// `Decimal(s)` for the plain numbers parse_number builds ("5.", ".5", "-0.70").
fn py_decimal(s: &str) -> Option<Decimal> {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", s.strip_prefix('+').unwrap_or(s)),
    };
    if digits.is_empty() || digits == "." || !digits.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
    let int = if int.is_empty() { "0" } else { int };
    let text = if frac.is_empty() {
        format!("{sign}{int}")
    } else {
        format!("{sign}{int}.{frac}")
    };
    Decimal::from_str_exact(&text).ok()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub value: Option<Decimal>,
    pub comparator: Option<&'static str>,
    pub text_code: Option<&'static str>,
    pub reason: Option<&'static str>,
}

pub fn parse_value(printed: &str, locale: &str, ucum: Option<&str>) -> Parsed {
    // the shared fold keeps a capital ẞ as ß, and stored names depend on it
    let f = fold(printed).replace('ß', "ss");
    let f = FLAG_TAIL.replace_all(&f, "");
    let f = f.trim();
    if let Some(code) = text_code(strip_chars(f, "() ")) {
        return Parsed {
            value: None,
            comparator: None,
            text_code: Some(code),
            reason: None,
        };
    }
    let base = unannotated_result(f);
    let titre = parse_titre(base);
    if titre.is_some() || base != f {
        return Parsed {
            value: None,
            comparator: titre.as_ref().and_then(|t| t.comparator),
            // A labelled titre with a pattern still carries its printed positive/negative code.
            text_code: (base != f)
                .then(|| text_code(base).or_else(|| titre.and_then(|t| t.label)))
                .flatten(),
            reason: None,
        };
    }
    let rest = f.trim_start_matches(['<', '>', '≤', '≥', '=']);
    let compared = normalize_comparator(&f[..f.len() - rest.len()])
        .map(|cmp| (cmp, rest))
        .or_else(|| written_comparator(f).map(|(cmp, rest)| (cmp, rest.strip_prefix(':').unwrap_or(rest))));
    let (cmp, number) = compared.map_or((None, f), |(cmp, rest)| (Some(cmp), rest.trim()));
    let (num, reason) = parse_number(number, locale, is_count_unit(ucum));
    Parsed {
        value: num,
        comparator: if num.is_some() { cmp } else { None },
        text_code: None,
        reason,
    }
}

pub fn looks_like_range(printed: &str) -> bool {
    LOOKS_LIKE_RANGE.is_match(printed)
}

// -------------------------------------------------------------------- ranges ----

const SEX_MALE: &str = r"hombres?|varon(?:es)?|masculino|male|men|maenner|manner|mann|hommes?";
const SEX_FEMALE: &str = r"mujer(?:es)?|femenino|female|women|frauen|frau|femmes?";
const PREG: &str = r"embarazo|embarazada|gestacion|pregnan\w*|schwanger\w*|grossesse|enceinte|\d\s*(?:er|o|º|ª|st|nd|rd)?\s*trimest\w*";
/// Every alternative of [`PREG`] holds one of these, so a text without them has no band for pregnancy.
const PREG_STEMS: [&str; 7] = [
    "embaraz",
    "gestacion",
    "pregnan",
    "schwanger",
    "grossesse",
    "enceinte",
    "trimest",
];
const ADULT: &str = r"adultos|adults?|erwachsene|adultes";
const CHILD: &str = r"ninos|children|kinder|enfants";
const YEARS: &str = r"(?:anos|years?|y|jahre|ans)\b";
const NUM: &str = r"[+-]?(?:\d[\d.,]*|[.,]\d+)";

re!(
    LABEL,
    format!(
        r"\b(?:(?P<male>{SEX_MALE})|(?P<female>{SEX_FEMALE})|(?P<preg>{PREG})|(?P<adult>{ADULT})|(?P<child>{CHILD}))\b\s*[:=]?"
    )
);
re!(AGE_SPAN, format!(r"(\d+)\s*(?:-|a|to|bis)\s*(\d+)\s*{YEARS}"));
re!(
    AGE_OPEN,
    format!(r"(>=|<=|>|<|mayores de|menores de|over|under|ab|plus de|moins de)\s*(\d+)\s*{YEARS}")
);
re!(
    SPAN,
    format!(r"(?P<lo>{NUM})\s*(?:-|–|—|\ba\b|\bto\b|\bbis\b)\s*(?P<hi>\d[\d.,]*)")
);
re!(
    UPPER,
    format!(
        r"(?P<op><=|=<|≤|<|hasta|up to|bis|jusqu'?a|inferior a|menor de|menor que|kleiner als|inferieur a)\s*(?P<hi>{NUM})"
    )
);
re!(
    LOWER,
    format!(r"(?P<op>>=|=>|≥|>|superior a|mayor de|mayor que|grosser als|superieur a|desde)\s*(?P<lo>{NUM})")
);

fn range(low: Option<Decimal>, high: Option<Decimal>, text: &str, applies: Map<String, Value>) -> RefRange {
    RefRange {
        low,
        high,
        text: text.to_string(),
        applies_to: Value::Object(applies),
        low_inclusive: true,
        high_inclusive: true,
        text_code: None,
    }
}

const MANUAL_NUM: &str = r"[+-−]?(?:\d+(?:[.,]\d+)?|[.,]\d+)";
re!(
    MANUAL_RANGE_UPPER,
    format!(r"^(?P<op><=|=<|≤|<)\s*(?P<hi>{MANUAL_NUM})$")
);
re!(
    MANUAL_RANGE_LOWER,
    format!(r"^(?P<op>>=|=>|≥|>)\s*(?P<lo>{MANUAL_NUM})$")
);
re!(
    MANUAL_RANGE_SPAN,
    format!(r"^(?P<lo>{MANUAL_NUM})\s*(?:-|–|—)\s*(?P<hi>{MANUAL_NUM})$")
);

/// Anchored whole-string reference range parser for manual entry.
/// Accepts a titre, a qualitative word, a one-sided numeric bound (`<.5`, `<= 14`, `>= 1,234`),
/// or a numeric span (`3-9`, `0,5 – 2,5`). Rejects partial/junk strings such as `"junk <14"`.
pub fn parse_manual_range(printed: &str) -> Option<RefRange> {
    let t = printed.trim();
    if t.is_empty() {
        return None;
    }
    if parse_titre(t).is_some() {
        return Some(range(None, None, t, Map::new()));
    }
    if let Some(code) = manual_text_code(t) {
        let mut r = range(None, None, t, Map::new());
        r.text_code = Some(code.into());
        return Some(r);
    }
    if let Some(m) = MANUAL_RANGE_UPPER.captures(t) {
        let hi = parse_manual_decimal(&m["hi"])?;
        let mut r = range(None, Some(hi), t, Map::new());
        r.high_inclusive = &m["op"] != "<";
        return Some(r);
    }
    if let Some(m) = MANUAL_RANGE_LOWER.captures(t) {
        let lo = parse_manual_decimal(&m["lo"])?;
        let mut r = range(Some(lo), None, t, Map::new());
        r.low_inclusive = &m["op"] != ">";
        return Some(r);
    }
    if let Some(m) = MANUAL_RANGE_SPAN.captures(t) {
        let lo = parse_manual_decimal(&m["lo"])?;
        let hi = parse_manual_decimal(&m["hi"])?;
        return Some(range(Some(lo), Some(hi), t, Map::new()));
    }
    None
}

/// A printed reference range into one range per condition ("Mujeres: 12-16 Hombres: 13-17").
pub fn parse_range(printed: &str, locale: &str, ucum: Option<&str>) -> Vec<RefRange> {
    if printed.trim().is_empty() {
        return Vec::new();
    }
    if range_titre(printed).is_some() {
        return vec![range(None, None, printed.trim(), Map::new())];
    }
    let count = is_count_unit(ucum);
    let mut out: Vec<RefRange> = Vec::new();
    let single = ENTRY_SPLIT.split(printed.trim()).count() == 1;
    // A line with a label and no value of its own ("Hombres:") continues on the next line. Split
    // before folding: fold turns line breaks into spaces, and a line break separates entries.
    let mut carry = String::new();
    for line in ENTRY_SPLIT.split(printed) {
        let chunk = if carry.is_empty() {
            fold(line)
        } else {
            format!("{carry} {}", fold(line)).trim().to_string()
        };
        let found = chunk_ranges(&chunk, locale, count);
        carry = if found.is_empty() { chunk } else { String::new() };
        out.extend(found);
    }
    if single && out.len() == 1 && applies_empty(&out[0].applies_to) {
        out[0].text = printed.trim().to_string();
        out[0].applies_to = Value::Object(Map::new());
    }
    out
}

fn applies_empty(v: &Value) -> bool {
    v.as_object().is_none_or(Map::is_empty)
}

fn chunk_ranges(chunk: &str, locale: &str, count: bool) -> Vec<RefRange> {
    let labels: Vec<Captures> = LABEL.captures_iter(chunk).collect();
    let mut pieces: Vec<(Map<String, Value>, &str)> = Vec::new();
    match labels.first() {
        None => pieces.push((Map::new(), chunk)),
        Some(first) => {
            let start = first.get(0).map_or(0, |m| m.start());
            if !strip_chars(&chunk[..start], " ,").is_empty() {
                pieces.push((Map::new(), &chunk[..start]));
            }
            for (i, m) in labels.iter().enumerate() {
                let end = labels
                    .get(i + 1)
                    .and_then(|n| n.get(0))
                    .map_or(chunk.len(), |n| n.start());
                let me = m.get(0).map_or(0, |x| x.end());
                pieces.push((label_applies(m), &chunk[me..end]));
            }
        }
    }
    pieces
        .into_iter()
        .filter_map(|(applies, text)| one_range(text, applies, locale, count))
        .collect()
}

fn label_applies(m: &Captures) -> Map<String, Value> {
    let mut a = Map::new();
    if m.name("male").is_some() {
        a.insert("sex".into(), "male".into());
    } else if m.name("female").is_some() {
        a.insert("sex".into(), "female".into());
    } else if m.name("preg").is_some() {
        a.insert("pregnancy".into(), true.into());
    } else if m.name("adult").is_some() {
        a.insert("age_min".into(), 18.into());
    } else {
        a.insert("age_max".into(), 17.into());
    }
    a
}

fn cut(t: &str, start: usize, end: usize) -> String {
    let joined = format!("{}{}", &t[..start], &t[end..]);
    strip_chars(&joined, " ,:").to_string()
}

pub(crate) fn range_titre(text: &str) -> Option<ParsedTitre> {
    let trimmed = text.trim();
    let t = if let Some((base, note)) = split_result_annotation(trimmed) {
        if !matches!(
            fold(note).as_str(),
            "ifi"
                | "ifa"
                | "iif"
                | "elisa"
                | "eia"
                | "clia"
                | "eclia"
                | "cmia"
                | "hep-2"
                | "hep2"
                | "inmunofluorescencia indirecta"
                | "indirect immunofluorescence"
        ) {
            return None;
        }
        base
    } else {
        trimmed
    };
    parse_titre(t).or_else(|| parse_titre(t.strip_prefix('(')?.strip_suffix(')')?))
}

fn one_range(text: &str, mut applies: Map<String, Value>, locale: &str, count: bool) -> Option<RefRange> {
    let mut t = strip_chars(text, " ,:").to_string();
    if let Some(m) = AGE_SPAN.captures(&t) {
        let lo: i64 = m[1].parse().ok()?;
        let hi: i64 = m[2].parse().ok()?;
        applies.insert("age_min".into(), lo.into());
        applies.insert("age_max".into(), hi.into());
        let whole = m.get(0)?;
        t = cut(&t, whole.start(), whole.end());
    } else if let Some(m) = AGE_OPEN.captures(&t) {
        let n: i64 = m[2].parse().ok()?;
        let op = &m[1];
        if matches!(op, ">" | ">=" | "mayores de" | "over" | "ab" | "plus de") {
            let bump = i64::from(matches!(op, ">" | "mayores de" | "over" | "plus de"));
            applies.insert("age_min".into(), (n + bump).into());
        } else {
            let bump = i64::from(matches!(op, "<" | "menores de" | "under" | "moins de"));
            applies.insert("age_max".into(), (n - bump).into());
        }
        let whole = m.get(0)?;
        t = cut(&t, whole.start(), whole.end());
    }
    if t.is_empty() {
        return None;
    }
    let label = strip_chars(text, " ,:");
    if range_titre(&t).is_some() {
        return Some(range(None, None, &t, applies));
    }
    // A numeric bound cannot end or start in the middle of a printed ratio.
    let standalone_bounds = |captures: &Captures<'_>| {
        ["lo", "hi"]
            .into_iter()
            .filter_map(|key| captures.name(key))
            .all(|bound| {
                let before = t[..bound.start()].trim_end();
                let after = t[bound.end()..].trim_start();
                !before
                    .strip_suffix(['/', '∶', ':'])
                    .is_some_and(|rest| rest.trim_end().ends_with(|c: char| c.is_ascii_digit()))
                    && !after
                        .strip_prefix(['/', '∶', ':'])
                        .is_some_and(|rest| rest.trim_start().starts_with(|c: char| c.is_ascii_digit()))
            })
    };
    if let Some(m) = SPAN.captures(&t).filter(standalone_bounds) {
        let (lo, _) = parse_number(&m["lo"], locale, count);
        let (hi, _) = parse_number(&m["hi"], locale, count);
        if lo.is_some() && hi.is_some() {
            return Some(range(lo, hi, label, applies));
        }
    }
    if let Some(m) = UPPER.captures(&t).filter(standalone_bounds) {
        let (hi, _) = parse_number(&m["hi"], locale, count);
        if hi.is_some() {
            let mut r = range(None, hi, label, applies);
            r.high_inclusive = &m["op"] != "<";
            return Some(r);
        }
    }
    if let Some(m) = LOWER.captures(&t).filter(standalone_bounds) {
        let (lo, _) = parse_number(&m["lo"], locale, count);
        if lo.is_some() {
            let mut r = range(lo, None, label, applies);
            r.low_inclusive = &m["op"] != ">";
            return Some(r);
        }
    }
    let code = text_code(strip_chars(&t, "() "))?;
    let mut r = range(None, None, label, applies);
    r.text_code = Some(code.into());
    Some(r)
}

/// True when a band applies to pregnancy (`1er trimestre`, `pregnancy`): its `applies_to` says so.
pub fn is_pregnancy_band(r: &RefRange) -> bool {
    truthy(r.applies_to.get("pregnancy"))
}

/// Whether a printed range names a pregnancy at all. When it does not, no reading of it, in any
/// language, has a band for one ([`is_pregnancy_band`]), so a reader of many results need not parse it.
pub(crate) fn names_pregnancy(printed: &str) -> bool {
    let text = fold(printed);
    PREG_STEMS.iter().any(|stem| text.contains(stem))
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// A person's age on a date as exact calendar counts: completed years, completed months and whole
/// days since birth. It is never negative: [`Age::on`] gives none for a date before the birth date.
/// A band's age bound is compared exactly in its own unit ([`AGE_KEYS`]): years with completed
/// years, months with completed months, days, hours and minutes with the whole days lived. An age
/// known only in years (`Age::years`) cannot place a bound given in months or smaller units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Age {
    years: i32,
    months: Option<i32>,
    days: Option<i64>,
}

impl Age {
    /// The age of someone born on `birth` on `date`, at every precision; none when `date` is before
    /// `birth` (a typo in either date), which places no age band, as a missing birth date does.
    pub fn on(birth: chrono::NaiveDate, date: chrono::NaiveDate) -> Option<Age> {
        use chrono::Datelike;
        if date < birth {
            return None;
        }
        let early = (date.month(), date.day()) < (birth.month(), birth.day());
        let years = date.year() - birth.year() - i32::from(early);
        let months = (date.year() - birth.year()) * 12 + date.month() as i32
            - birth.month() as i32
            - i32::from(date.day() < birth.day());
        Some(Age {
            years,
            months: Some(months),
            days: Some((date - birth).num_days()),
        })
    }

    /// An age known in completed years only.
    pub fn years(years: i32) -> Age {
        Age {
            years,
            months: None,
            days: None,
        }
    }

    /// Completed years.
    pub fn in_years(&self) -> i32 {
        self.years
    }

    /// This age as a count of `unit`, exactly: completed years or months, or the whole days lived
    /// as days, hours or minutes. None when the age is not known at that precision.
    fn count(&self, unit: AgeUnit) -> Option<Decimal> {
        Some(match unit {
            AgeUnit::Years => Decimal::from(self.years),
            AgeUnit::Months => Decimal::from(self.months?),
            AgeUnit::Days => Decimal::from(self.days?),
            AgeUnit::Hours => Decimal::from(self.days?.checked_mul(24)?),
            AgeUnit::Minutes => Decimal::from(self.days?.checked_mul(1440)?),
        })
    }
}

/// The unit a band's age bound is stored in. A bound in weeks is stored in days (7 per week),
/// so every bound is an exact decimal count of one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgeUnit {
    Years,
    Months,
    Days,
    Hours,
    Minutes,
}

impl AgeUnit {
    /// The `ref_applies` key suffix of a bound in this unit (`age_min` + suffix).
    pub fn suffix(self) -> &'static str {
        match self {
            AgeUnit::Years => "",
            AgeUnit::Months => "_months",
            AgeUnit::Days => "_days",
            AgeUnit::Hours => "_hours",
            AgeUnit::Minutes => "_minutes",
        }
    }
}

/// The `ref_applies` keys of an age bound, each with the unit its number counts.
pub const AGE_KEYS: [&str; 10] = [
    "age_min",
    "age_max",
    "age_min_months",
    "age_max_months",
    "age_min_days",
    "age_max_days",
    "age_min_hours",
    "age_max_hours",
    "age_min_minutes",
    "age_max_minutes",
];

fn age_key_unit(key: &str) -> AgeUnit {
    match key.trim_start_matches("age_min").trim_start_matches("age_max") {
        "_months" => AgeUnit::Months,
        "_days" => AgeUnit::Days,
        "_hours" => AgeUnit::Hours,
        "_minutes" => AgeUnit::Minutes,
        _ => AgeUnit::Years,
    }
}

/// A JSON number as the exact decimal it is written as (`28`, `0.5`, `1e-3`); none for anything
/// else. Read from its text, never through a float, so `28` stays 28.
pub fn exact_decimal(v: &Value) -> Option<Decimal> {
    let Value::Number(n) = v else { return None };
    let text = n.to_string();
    Decimal::from_str_exact(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

/// True when the age fits every age bound of `a`; false when it does not, or when a bound is given
/// at a precision the age is not known in. Month bounds compare against completed months, matching
/// the completed-years rule.
fn age_fits(a: &Map<String, Value>, age: Option<&Age>) -> bool {
    for key in AGE_KEYS {
        let Some(bound) = a.get(key) else { continue };
        let Some(age) = age else { return false };
        let unit = age_key_unit(key);
        let Some(bound) = exact_decimal(bound) else {
            return false;
        };
        let Some(here) = age.count(unit) else {
            return false;
        };
        let fits = if key.starts_with("age_min") {
            here >= bound
        } else {
            here <= bound
        };
        if !fits {
            return false;
        }
    }
    true
}

/// The range that applies to this person; None when none does or two equally specific disagree.
pub fn pick_range<'r>(ranges: &'r [RefRange], sex: Option<&str>, age_years: Option<i32>) -> Option<&'r RefRange> {
    pick_range_at(ranges, sex, age_years.map(Age::years).as_ref())
}

/// [`pick_range`] with the age at every precision, so a band whose age is given in months or days
/// is placed by the age in months or days.
pub fn pick_range_at<'r>(ranges: &'r [RefRange], sex: Option<&str>, age: Option<&Age>) -> Option<&'r RefRange> {
    pick_range_by(ranges, sex, age, |_, _| true)
}

/// True when `ranges` has two or more equally specific applicable bands that disagree for `(sex,
/// age)` (as opposed to no band applying or missing demographics).
pub fn has_conflicting_tie(ranges: &[RefRange], sex: Option<&str>, age: Option<&Age>) -> bool {
    let empty = Map::new();
    let mut best: Option<usize> = None;
    let mut top_count = 0usize;
    for r in ranges {
        let a = r.applies_to.as_object().unwrap_or(&empty);
        if truthy(a.get("pregnancy")) {
            continue;
        }
        if let Some(s) = a.get("sex")
            && s.as_str() != sex
        {
            continue;
        }
        if !age_fits(a, age) {
            continue;
        }
        let n = a.len();
        match best {
            Some(b) if n > b => {
                best = Some(n);
                top_count = 1;
            }
            Some(b) if n == b => top_count += 1,
            None => {
                best = Some(n);
                top_count = 1;
            }
            _ => {}
        }
    }
    top_count >= 2 && pick_range_at(ranges, sex, age).is_none()
}

/// [`pick_range_at`], where two equally specific bands that read the same are one band only when
/// `same` also says so (a structured source's bands in two units, [`crate::pick_sent_range`]).
pub fn pick_range_by<'r>(
    ranges: &'r [RefRange],
    sex: Option<&str>,
    age: Option<&Age>,
    same: impl Fn(&RefRange, &RefRange) -> bool,
) -> Option<&'r RefRange> {
    pick_range_by_in(ranges, sex, age, "en", |_| None, same)
}

/// [`pick_range_by`] using `lang` and each band's effective unit (`band_unit`) to parse text-only
/// ranges with the same parser that will judge them (`parse_range`).
pub fn pick_range_by_in<'r, 'u>(
    ranges: &'r [RefRange],
    sex: Option<&str>,
    age: Option<&Age>,
    lang: &str,
    band_unit: impl Fn(&RefRange) -> Option<&'u str>,
    same: impl Fn(&RefRange, &RefRange) -> bool,
) -> Option<&'r RefRange> {
    let empty = Map::new();
    let mut fits: Vec<(&'r RefRange, usize)> = Vec::new();
    for r in ranges {
        let a = r.applies_to.as_object().unwrap_or(&empty);
        if truthy(a.get("pregnancy")) {
            continue; // we do not know a pregnancy stage in v0.1: never pick a trimester range
        }
        if let Some(s) = a.get("sex")
            && s.as_str() != sex
        {
            continue;
        }
        if !age_fits(a, age) {
            continue;
        }
        fits.push((r, a.len()));
    }
    let best = fits.iter().map(|(_, n)| *n).max()?;
    let mut top: Vec<&'r RefRange> = fits.iter().filter(|(_, n)| *n == best).map(|(r, _)| *r).collect();
    // Break adjacent-band boundary ties (e.g. "1-6 mo" vs "6-12 mo" at 6m15d) in favour of the
    // band whose lower age bound equals the person's completed age count in that unit, ONLY when
    // every excluded band ends at that exact same boundary in the same age unit (so genuinely
    // overlapping bands like "1-7 mo" vs "6-12 mo" stay an ambiguous tie and return None).
    if top.len() > 1
        && let Some(age) = age
    {
        let start_boundary = |r: &RefRange| -> Option<(AgeUnit, Decimal)> {
            let a = r.applies_to.as_object().unwrap_or(&empty);
            AGE_KEYS.iter().filter(|k| k.starts_with("age_min")).find_map(|key| {
                let bound = a.get(*key).and_then(exact_decimal)?;
                (age.count(age_key_unit(key)) == Some(bound)).then_some((age_key_unit(key), bound))
            })
        };
        let ends_at = |r: &RefRange, unit: AgeUnit, bound: Decimal| -> bool {
            let a = r.applies_to.as_object().unwrap_or(&empty);
            AGE_KEYS
                .iter()
                .filter(|k| k.starts_with("age_max") && age_key_unit(k) == unit)
                .any(|key| a.get(*key).and_then(exact_decimal) == Some(bound))
        };
        let mut preferred: Vec<&'r RefRange> = Vec::new();
        let mut excluded: Vec<&'r RefRange> = Vec::new();
        let mut boundary: Option<(AgeUnit, Decimal)> = None;
        let mut single_boundary = true;
        for &r in &top {
            if let Some(b) = start_boundary(r) {
                if let Some(prev) = boundary
                    && prev != b
                {
                    single_boundary = false;
                }
                boundary = Some(b);
                preferred.push(r);
            } else {
                excluded.push(r);
            }
        }
        if single_boundary
            && !preferred.is_empty()
            && !excluded.is_empty()
            && let Some((unit, bound)) = boundary
            && excluded.iter().all(|r| ends_at(r, unit, bound))
        {
            top = preferred;
        }
    }
    let first = top[0];
    let bounds = |r: &RefRange| (r.low, r.high, r.low_inclusive, r.high_inclusive);
    let first_titre = range_titre(&first.text);
    // a band with no numbers and no code judges by its text, read with `parse_range` in the
    // resource's language and the band's effective unit (falling back to manual/folded text),
    // unless it reads as a titre, which the titre reading compares (`<1/80 (IFI)` is `<1:80 (IFI)`)
    let text_reading = |r: &'r RefRange| {
        (r.low.is_none() && r.high.is_none() && r.text_code.is_none() && range_titre(&r.text).is_none()).then(|| {
            let parsed = parse_range(&r.text, lang, band_unit(r));
            if let Some(p) = pick_range_at(&parsed, sex, age) {
                Ok((bounds(p), p.text_code.clone()))
            } else if let Some(p) = parse_manual_range(&r.text) {
                Ok((bounds(&p), p.text_code))
            } else {
                Err(r.text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
            }
        })
    };
    let first_reading = text_reading(first);
    if top.iter().copied().skip(1).any(|r| {
        bounds(r) != bounds(first)
            || r.text_code != first.text_code
            || range_titre(&r.text) != first_titre
            || text_reading(r) != first_reading
            || !same(r, first)
    }) {
        return None;
    }
    Some(first)
}

/// L, N, H or A from the printed range only (HL7 ObservationInterpretation). None without a range.
pub fn interpret(
    value: Option<Decimal>,
    text_code: Option<&str>,
    r: Option<&RefRange>,
    comparator: Option<&str>,
) -> Option<&'static str> {
    let r = r?;
    if let Some(expected) = r.text_code.as_deref() {
        let tc = text_code?;
        let same = same_text_code(tc, expected);
        return Some(if same { "N" } else { "A" });
    }
    let value = value?;
    if r.low.is_none() && r.high.is_none() {
        return None;
    }
    let (lo, hi) = (r.low, r.high);
    if let (Some(lo), Some(hi)) = (lo, hi)
        && lo >= hi
    {
        // bounds out of order judge nothing, whoever stored them
        return None;
    }
    let below = lo.is_some_and(|lo| value < lo || (value == lo && !r.low_inclusive));
    let above = hi.is_some_and(|hi| value > hi || (value == hi && !r.high_inclusive));
    if matches!(comparator, Some("<" | "<=")) {
        // the true value is at most `value` (below it for "<")
        if below || (lo == Some(value) && comparator == Some("<")) {
            return Some("L");
        }
        // "<5" against a range "<5" is inside it: the endpoint is the comparator's, not the range's
        let under_hi = hi.is_none_or(|hi| value < hi || (value == hi && (comparator == Some("<") || r.high_inclusive)));
        if lo.is_none() && under_hi {
            return Some("N");
        }
        return None;
    }
    if matches!(comparator, Some(">" | ">=")) {
        // the true value is at least `value` (above it for ">")
        if above || (hi == Some(value) && comparator == Some(">")) {
            return Some("H");
        }
        let over_lo = lo.is_none_or(|lo| value > lo || (value == lo && (comparator == Some(">") || r.low_inclusive)));
        if hi.is_none() && over_lo {
            return Some("N");
        }
        return None;
    }
    Some(if below {
        "L"
    } else if above {
        "H"
    } else {
        "N"
    })
}

fn flag_word(s: &str) -> Option<&'static str> {
    Some(match s {
        "h" | "high" | "alto" | "alta" | "hoch" | "haut" | "eleve" | "elevado" | "elevada" | "↑" | "+" | ">" => "H",
        "l" | "low" | "bajo" | "baja" | "niedrig" | "bas" | "↓" | "<" | "-" | "disminuido" => "L",
        "hh" | ">>" | "↑↑" | "critico alto" | "critical high" => "HH",
        "ll" | "<<" | "↓↓" | "critico bajo" | "critical low" => "LL",
        "*" | "**" | "a" | "abnormal" | "anormal" | "anomalo" | "pathologisch" | "patologico" => "A",
        "n" | "normal" => "N",
        _ => return None,
    })
}

pub fn printed_flag_code(printed: Option<&str>) -> Option<&'static str> {
    let printed = printed?;
    if printed.trim().is_empty() {
        return None;
    }
    let folded = fold(printed);
    let key = strip_chars(&folded, "() ");
    flag_word(if key.is_empty() { printed.trim() } else { key })
}

/// A printed flag that contradicts the range: a strong sign of a mis-read range or column shift.
pub fn flag_disagrees(printed: Option<&str>, computed: Option<&str>) -> bool {
    let (Some(p), Some(c)) = (printed, computed) else {
        return false;
    };
    match p {
        "H" | "HH" => !matches!(c, "H" | "HH"),
        "L" | "LL" => !matches!(c, "L" | "LL"),
        "A" => c == "N",
        "N" => c != "N",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reading thousands of results parses only the ranges that name a pregnancy, so every range that
    /// parses to a band for one must name it.
    #[test]
    fn every_range_with_a_band_for_pregnancy_names_it() {
        let labels = [
            "Embarazo",
            "EMBARAZADA",
            "Gestación",
            "Pregnancy",
            "Pregnant",
            "Schwangere",
            "Schwangerschaft",
            "Grossesse",
            "Enceinte",
            "1er trimestre",
            "2 º Trimestre",
            "3rd trimester",
        ];
        for lang in crate::tables::LANGS {
            for label in labels {
                for printed in [format!("{label}: 11 - 14"), format!("12 - 16\n{label}:\n11 - 14")] {
                    let bands = parse_range(&printed, lang, None);
                    assert!(bands.iter().any(is_pregnancy_band), "{lang} {printed:?}: {bands:?}");
                    assert!(names_pregnancy(&printed), "{lang} {printed:?}");
                }
            }
        }
        for printed in [
            "40-80",
            "Mujeres: 12,0-16,0 g/dL; Hombres: 13,5-17,5 g/dL",
            "Adults: < 5",
            "",
        ] {
            assert!(!names_pregnancy(printed), "{printed:?}");
        }
    }

    #[test]
    fn a_text_result_is_judged_on_the_code_its_columns_read_as() {
        use rust_decimal::Decimal;
        // a known stored code, in any spelling, is that result
        assert_eq!(
            judged_text_code(Some("negative"), None, Some("Neg")).as_deref(),
            Some("negative")
        );
        assert_eq!(
            judged_text_code(Some("Negativo"), None, None).as_deref(),
            Some("negative")
        );
        // no code (a FHIR valueString) or a code that is not a result word: the printed text decides
        assert_eq!(
            judged_text_code(None, None, Some("Negative")).as_deref(),
            Some("negative")
        );
        assert_eq!(
            judged_text_code(Some("260385009"), None, Some("Negative")).as_deref(),
            Some("negative")
        );
        // nothing reads as a result: the stored code stays as it is
        assert_eq!(
            judged_text_code(Some("x-code"), None, Some("see note")).as_deref(),
            Some("x-code")
        );
        assert_eq!(judged_text_code(None, None, Some("see note")), None);
        // a number is never judged by a text code
        assert_eq!(judged_text_code(None, Some(Decimal::from(5)), Some("Negative")), None);
    }

    #[test]
    fn repr_like_python() {
        assert_eq!(py_repr("mg/dL"), "'mg/dL'");
        assert_eq!(py_repr("jusqu'a"), "\"jusqu'a\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("1\u{a0}2\n"), "'1\\xa02\\n'");
        assert_eq!(py_repr("µg"), "'µg'");
    }

    #[test]
    fn qualified_titre_ranges_keep_the_literal_without_numeric_bounds() {
        for printed in ["< 1/80 (IFI)", "1:40 (ELISA)", "1:40 (Hep-2)", "Negativo (<1/80)"] {
            let ranges = parse_range(printed, "es", None);
            assert_eq!(ranges.len(), 1, "{printed}");
            let range = &ranges[0];
            assert_eq!((range.low, range.high), (None, None), "{printed}");
            assert_eq!(range.text, printed);
        }
        assert_eq!(interpret_titre("1/160", "<1/80 (IFI)"), Some("A"));
        assert_eq!(interpret_titre("1/40", "<1/80 (IFI)"), Some("N"));
        for printed in [
            "inferior a 1/80",
            "1/40 - 1/80",
            "<1∶0",
            "<>1/80",
            "<1/80 (negativo)",
            "≥1/160 (reactivo)",
            "≥1/160 (+)",
            "≥1/160 (H)",
            "1:40 (método X)",
            "1:40 (2)",
        ] {
            assert!(parse_range(printed, "es", None).is_empty(), "{printed}");
        }
    }

    #[test]
    fn annotated_qualitative_titre_is_one_literal_result() {
        assert!(is_literal_result("Positivo 1/320 (AC-4)"));
        assert!(!is_literal_result("Negativo (1/0)"));
        let printed = "Positivo ≥1∶320 (AC-4)";
        assert!(is_literal_result(printed));
        let parsed = parse_value(printed, "es", None);
        assert_eq!(
            (parsed.value, parsed.comparator, parsed.reason),
            (None, Some(">="), None)
        );
    }

    #[test]
    fn decimals_keep_their_printed_scale() {
        assert_eq!(py_decimal("1.200").map(|d| d.scale()), Some(3));
        assert_eq!(py_decimal("5.").map(|d| d.to_string()), Some("5".into()));
        assert_eq!(py_decimal(".5").map(|d| d.to_string()), Some("0.5".into()));
        assert_eq!(py_decimal("-0.70").map(|d| d.to_string()), Some("-0.70".into()));
    }

    #[test]
    fn manual_decimal_never_uses_thousands_heuristics_and_rejects_overflow() {
        assert_eq!(
            parse_manual_decimal("1.234").map(|d| d.to_string()),
            Some("1.234".into())
        );
        assert_eq!(
            parse_manual_decimal("1,234").map(|d| d.to_string()),
            Some("1.234".into())
        );
        assert_eq!(parse_manual_decimal(".5").map(|d| d.to_string()), Some("0.5".into()));
        assert_eq!(parse_manual_decimal(",5").map(|d| d.to_string()), Some("0.5".into()));
        assert_eq!(parse_manual_decimal("−2,5").map(|d| d.to_string()), Some("-2.5".into()));
        assert_eq!(parse_manual_decimal("1.234.567"), None);
        assert_eq!(parse_manual_decimal("1,234.56"), None);
        assert_eq!(parse_manual_decimal("123456789012345678901234567890"), None);
    }

    #[test]
    fn manual_range_is_anchored_and_handles_leading_dot() {
        let r = parse_manual_range("<.5").expect("<.5 parses");
        assert_eq!(r.high.map(|d| d.to_string()), Some("0.5".into()));
        assert!(!r.high_inclusive);
        assert!(parse_manual_range("junk <14").is_none());
        let r2 = parse_manual_range("<= 1.234").expect("<= 1.234 parses");
        assert_eq!(r2.high.map(|d| d.to_string()), Some("1.234".into()));
        assert!(r2.high_inclusive);
        let r3 = parse_manual_range("3-9").expect("3-9 parses");
        assert_eq!(r3.low.map(|d| d.to_string()), Some("3".into()));
        assert_eq!(r3.high.map(|d| d.to_string()), Some("9".into()));
        assert!(parse_manual_range("<1/80").is_some());
        assert!(parse_manual_range(">=1/80").is_some());
        assert_eq!(
            parse_manual_range("Negativo").and_then(|r| r.text_code),
            Some("negative".into())
        );
    }

    #[test]
    fn report_bounds_accept_leading_decimal_points() {
        let ranges = parse_range("Adultos: <.5", "es", None);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].high, Some(Decimal::new(5, 1)));
        assert!(!ranges[0].high_inclusive);
    }

    #[test]
    fn report_titre_ranges_interpret_the_cutoff_after_age_qualifiers() {
        let ranges = parse_range("18-65 years: <1/80; under 18 years: <1/40", "en", None);
        let adult = pick_range(&ranges, None, Some(30)).expect("adult range");
        let child = pick_range(&ranges, None, Some(12)).expect("child range");
        assert_eq!(adult.applies_to, serde_json::json!({"age_min": 18, "age_max": 65}));
        assert_eq!(child.applies_to, serde_json::json!({"age_max": 17}));
        assert_eq!(interpret_titre("1/40", &adult.text), Some("N"), "adult cutoff");
        assert_eq!(interpret_titre("1/40", &child.text), Some("A"), "child cutoff");
    }

    #[test]
    fn report_titre_ranges_keep_label_parentheses_and_compare_semantically() {
        for raw in ["Negative (<1/80)", "(Negative (<1/80))"] {
            let ranges = parse_range(raw, "en", None);
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].high, None, "{raw}");
            assert_eq!(interpret_titre("1/160", &ranges[0].text), Some("A"), "{raw}");
        }
        let conflicting = parse_range("<1/80; <1/160", "en", None);
        assert!(pick_range(&conflicting, None, None).is_none());
        let equivalent = parse_range("<1/80; <1:80", "en", None);
        assert!(pick_range(&equivalent, None, None).is_some());
    }

    #[test]
    fn a_titre_label_decides_interpretation_against_qualitative_references() {
        for (value, expected, flag) in [
            ("Negativo 1/40", "Negativo", "N"),
            ("Negativo (<1/80)", "Negativo", "N"),
            ("Negativo (<1/80)", "Positivo", "A"),
            ("Positivo (<1/80)", "Negativo", "A"),
            ("Positivo (>1/80)", "Positivo", "N"),
            ("Negativo 1/40", "No detectado", "N"),
        ] {
            assert_eq!(
                interpret_titre(value, expected),
                Some(flag),
                "{value} against {expected}"
            );
        }
        assert_eq!(interpret_titre("<1/80", "Negativo"), None);
    }

    #[test]
    fn interpret_titre_handles_upper_and_lower_bounds_and_labelled() {
        assert_eq!(interpret_titre("1/160", "<1/80"), Some("A"));
        assert_eq!(interpret_titre("1/40", "<1/80"), Some("N"));
        assert_eq!(interpret_titre("1/80", "<1/80"), Some("A"));
        assert_eq!(interpret_titre("1/80", "<=1/80"), Some("N"));
        assert_eq!(interpret_titre("1/160", ">=1/80"), Some("N"));
        assert_eq!(interpret_titre("1/80", ">=1/80"), Some("N"));
        assert_eq!(interpret_titre("1/80", ">1/80"), Some("A"));
        assert_eq!(interpret_titre("1/40", ">=1/80"), Some("A"));
        assert_eq!(interpret_titre("<1/80", ">=1/80"), Some("A"));
        assert_eq!(interpret_titre(">=1/160", ">=1/80"), Some("N"));
        assert_eq!(interpret_titre(">=1/40", ">=1/80"), None);
        assert_eq!(interpret_titre("Positivo 1/320", "<1/80"), Some("A"));
        assert_eq!(interpret_titre("1/0", "<1/80"), None);
        assert_eq!(interpret_titre("<>1/80", "<1/80"), None);
    }

    #[test]
    fn parse_value_preserves_titre_comparator_and_rejects_malformed() {
        let p = parse_value("<1/80", "es", None);
        assert_eq!(p.value, None);
        assert_eq!(p.comparator, Some("<"));
        assert_eq!(p.text_code, None);

        let p2 = parse_value("Positivo 1/320", "es", None);
        assert_eq!(p2.value, None);
        assert_eq!(p2.comparator, None);
        assert_eq!(p2.text_code, None);
    }

    #[test]
    fn a_band_in_months_is_placed_by_the_age_in_months() {
        use chrono::NaiveDate;
        use serde_json::json;
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("date");
        let age = |born, on| Age::on(born, on).expect("born before the date");
        use rust_decimal::Decimal;
        let band = |applies: Value, high: i64| {
            let applies = applies.as_object().cloned().unwrap_or_default();
            range(None, Some(Decimal::from(high)), "", applies)
        };
        let ranges = [
            band(json!({"age_max_months": 6}), 40),
            band(json!({"age_min_months": 6, "age_max_months": 12}), 80),
            band(json!({"age_min": 1}), 100),
        ];
        // nine months old: zero completed years, nine completed months
        let infant = age(day(2026, 1, 1), day(2026, 10, 1));
        assert_eq!(infant.in_years(), 0);
        assert_eq!(
            pick_range_at(&ranges, None, Some(&infant)).and_then(|r| r.high),
            Some(Decimal::from(80))
        );
        let newborn = age(day(2026, 1, 1), day(2026, 3, 31));
        assert_eq!(
            pick_range_at(&ranges, None, Some(&newborn)).and_then(|r| r.high),
            Some(Decimal::from(40))
        );
        let toddler = age(day(2025, 1, 31), day(2026, 3, 1));
        assert_eq!(
            pick_range_at(&ranges, None, Some(&toddler)).and_then(|r| r.high),
            Some(Decimal::from(100))
        );
        // an age known in years only places no band given in months
        assert!(pick_range_at(&ranges[..2], None, Some(&Age::years(0))).is_none());
        assert!(pick_range(&ranges[..2], None, Some(0)).is_none());
        // days, and a month that has not come round yet on the day of the month
        let days = [
            band(json!({"age_max_days": 28}), 10),
            band(json!({"age_min_days": 29}), 20),
        ];
        assert_eq!(
            pick_range_at(&days, None, Some(&age(day(2026, 1, 1), day(2026, 1, 20)))).and_then(|r| r.high),
            Some(Decimal::from(10))
        );
        assert_eq!(age(day(2026, 1, 31), day(2026, 2, 28)).months, Some(0));
    }

    /// Every day of the first 60 against neonatal bands given in days and in weeks, as the FHIR
    /// mapper stores them: each day falls in exactly the band its count says, with the edges at
    /// day 7, 14, 28 and 29 exact.
    #[test]
    fn every_day_of_the_first_sixty_lands_in_its_neonatal_band() {
        use chrono::{Days, NaiveDate};
        use serde_json::json;
        let born = NaiveDate::from_ymd_opt(2026, 1, 31).expect("date");
        let band = |applies: Value, high: i64| {
            let applies = applies.as_object().cloned().unwrap_or_default();
            range(None, Some(Decimal::from(high)), "", applies)
        };
        // 0–28 d, >= 29 d
        let by_days = [
            band(json!({"age_max_days": 28}), 1),
            band(json!({"age_min_days": 29}), 2),
        ];
        // 0–1 wk (7 d), 8–14 d, 15 d – 4 wk (28 d), >= 29 d
        let by_weeks = [
            band(json!({"age_max_days": 7}), 1),
            band(json!({"age_min_days": 8, "age_max_days": 14}), 2),
            band(json!({"age_min_days": 15, "age_max_days": 28}), 3),
            band(json!({"age_min_days": 29}), 4),
        ];
        // 0–24 h, 25 h – 7 d in hours (168 h), > 7 d in minutes (10081 min)
        let by_hours = [
            band(json!({"age_max_hours": 24}), 1),
            band(json!({"age_min_hours": 25, "age_max_hours": 168}), 2),
            band(json!({"age_min_minutes": 10081}), 3),
        ];
        for n in 0..=60u64 {
            let on = born + Days::new(n);
            let age = Age::on(born, on).expect("born before the date");
            assert_eq!(age.days, Some(n as i64), "day {n}");
            let high = |bands: &[RefRange]| pick_range_at(bands, None, Some(&age)).and_then(|r| r.high);
            let want_days = if n <= 28 { 1 } else { 2 };
            assert_eq!(high(&by_days), Some(Decimal::from(want_days)), "days band on day {n}");
            let want_weeks = match n {
                0..=7 => 1,
                8..=14 => 2,
                15..=28 => 3,
                _ => 4,
            };
            assert_eq!(
                high(&by_weeks),
                Some(Decimal::from(want_weeks)),
                "weeks band on day {n}"
            );
            // a day lived counts 24 hours: day 1 is 24 h, day 2 is 48 h
            let want_hours = match n {
                0..=1 => Some(1),
                2..=7 => Some(2),
                _ => Some(3),
            };
            assert_eq!(high(&by_hours), want_hours.map(Decimal::from), "hours band on day {n}");
        }
    }

    /// Completed months turn on the day of the month the person was born on, or on the last day of
    /// a shorter month only once that day has passed; years the same.
    #[test]
    fn completed_months_and_years_turn_on_the_birth_day() {
        use chrono::NaiveDate;
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("date");
        let cases = [
            // (born, on, years, months, days)
            ((2026, 1, 31), (2026, 1, 31), 0, 0, 0),
            ((2026, 1, 31), (2026, 2, 28), 0, 0, 28),
            ((2026, 1, 31), (2026, 3, 1), 0, 1, 29),
            ((2026, 1, 31), (2026, 3, 30), 0, 1, 58),
            ((2026, 1, 31), (2026, 3, 31), 0, 2, 59),
            ((2026, 1, 15), (2026, 2, 14), 0, 0, 30),
            ((2026, 1, 15), (2026, 2, 15), 0, 1, 31),
            ((2025, 6, 10), (2026, 6, 9), 0, 11, 364),
            ((2025, 6, 10), (2026, 6, 10), 1, 12, 365),
            ((2024, 2, 29), (2025, 2, 28), 0, 11, 365),
            ((2024, 2, 29), (2025, 3, 1), 1, 12, 366),
        ];
        for (born, on, years, months, days) in cases {
            let age = Age::on(day(born.0, born.1, born.2), day(on.0, on.1, on.2)).expect("born before the date");
            assert_eq!(
                (age.years, age.months, age.days),
                (years, Some(months), Some(days)),
                "born {born:?}, on {on:?}"
            );
        }
    }

    /// A date before the birth date gives no age, and no age band applies to it: an open-ended
    /// band (`<= 28 d`, `<= 17 a`) never matches a negative age.
    #[test]
    fn a_date_before_birth_has_no_age_and_places_no_band() {
        use chrono::NaiveDate;
        use serde_json::json;
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("date");
        assert_eq!(Age::on(day(2026, 10, 1), day(2026, 1, 1)), None);
        assert_eq!(Age::on(day(2026, 1, 2), day(2026, 1, 1)), None);
        assert!(Age::on(day(2026, 1, 1), day(2026, 1, 1)).is_some());
        let band = |applies: Value, high: i64| {
            let applies = applies.as_object().cloned().unwrap_or_default();
            range(None, Some(Decimal::from(high)), "", applies)
        };
        let bands = [
            band(json!({"age_max_days": 28}), 10),
            band(json!({"age_max_months": 6}), 40),
            band(json!({"age_max": 17}), 60),
            band(json!({"age_min": 18}), 80),
        ];
        let age = Age::on(day(2026, 10, 1), day(2026, 1, 1));
        for b in &bands {
            assert!(
                pick_range_at(std::slice::from_ref(b), None, age.as_ref()).is_none(),
                "{:?} placed before birth",
                b.applies_to
            );
        }
    }

    /// A bound is read as the decimal it is written as, never through a float.
    #[test]
    fn age_bounds_are_read_as_exact_decimals() {
        use serde_json::json;
        assert_eq!(exact_decimal(&json!(28)), Some(Decimal::from(28)));
        assert_eq!(exact_decimal(&json!(0.5)), Some(Decimal::new(5, 1)));
        assert_eq!(exact_decimal(&json!(36.525)), Some(Decimal::new(36525, 3)));
        assert_eq!(exact_decimal(&json!("28")), None);
    }

    /// Ranges with no numbers and no code are judged by their text: two that apply and read
    /// differently are not picked, as bands with different numbers are not; the same range written
    /// twice still is.
    #[test]
    fn text_ranges_that_read_differently_are_not_picked() {
        let band = |text: &str| RefRange {
            low: None,
            high: None,
            text: text.into(),
            applies_to: serde_json::json!({"age_min": 0}),
            low_inclusive: true,
            high_inclusive: true,
            text_code: None,
        };
        let child = Age::years(9);
        assert!(pick_range_at(&[band("< 50"), band("< 80")], None, Some(&child)).is_none());
        assert!(pick_range_at(&[band("< 50"), band("<50")], None, Some(&child)).is_some());
        assert!(pick_range_at(&[band("< 50"), band("< 50")], None, Some(&child)).is_some());
    }

    #[test]
    fn month_bounds_use_completed_months_and_tie_on_shared_boundary() {
        let birth = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("birth");
        let six_m_15d = Age::on(birth, chrono::NaiveDate::from_ymd_opt(2026, 7, 16).expect("d"));
        let band = |applies: Value, hi: i64| RefRange {
            low: None,
            high: Some(Decimal::from(hi)),
            text: format!("< {hi}"),
            applies_to: applies,
            low_inclusive: true,
            high_inclusive: true,
            text_code: None,
        };
        // Disjoint completed-month bands: 0-6 months vs 7-12 months -> baby aged 6m15d falls in 0-6.
        let disjoint = [
            band(serde_json::json!({"age_min_months": 0, "age_max_months": 6}), 50),
            band(serde_json::json!({"age_min_months": 7, "age_max_months": 12}), 80),
        ];
        assert_eq!(
            pick_range_at(&disjoint, None, six_m_15d.as_ref()).and_then(|r| r.high),
            Some(Decimal::from(50)),
        );
        // O6: shared inclusive boundary (1-6 months vs 6-12 months) at 6m15d breaks the tie in
        // favour of the band whose minimum equals the completed count (6-12 months).
        let shared = [
            band(serde_json::json!({"age_min_months": 1, "age_max_months": 6}), 50),
            band(serde_json::json!({"age_min_months": 6, "age_max_months": 12}), 80),
        ];
        assert_eq!(
            pick_range_at(&shared, None, six_m_15d.as_ref()).and_then(|r| r.high),
            Some(Decimal::from(80)),
        );
        // 4950292195: genuinely overlapping bands (1-7 months vs 6-12 months) at 6m15d do NOT
        // share a boundary (7 != 6), so pick_range_at must return None.
        let overlap = [
            band(serde_json::json!({"age_min_months": 1, "age_max_months": 7}), 50),
            band(serde_json::json!({"age_min_months": 6, "age_max_months": 12}), 80),
        ];
        assert_eq!(
            pick_range_at(&overlap, None, six_m_15d.as_ref()),
            None,
            "1-7 mo vs 6-12 mo at 6m15d is a genuine overlap and must return None"
        );
    }
}
