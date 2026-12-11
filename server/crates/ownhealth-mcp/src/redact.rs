//! Per-token identity modes (`mcp/redact.py`, mcp.md 9.6), applied to the rendered response after
//! `state_hash`.
//!
//! | Mode         | Names and IDs                          | Providers       | Dates             | Free text |
//! |--------------|----------------------------------------|-----------------|-------------------|-----------|
//! | full         | as stored                              | as stored       | exact             | wrapped   |
//! | pseudonymous | slug; detectors scrub IDs, phones, ... | role ("lab")    | exact             | scrubbed  |
//! | minimal      | as pseudonymous                        | as pseudonymous | relative to as_of | dropped   |
//!
//! Structured values (numbers, units, codes, ranges) are never touched, so trends survive every mode.

use std::sync::LazyLock;

use chrono::NaiveDate;
use regex::Regex;
use serde_json::{Map, Value};

use crate::envelope::is_untrusted;

pub const MODES: [&str; 3] = ["full", "pseudonymous", "minimal"];

const PROVIDER_KEYS: [&str; 5] = ["provider", "provider_name", "lab", "clinician", "performer"];
const DROP_KEYS_PSEUDO: [&str; 7] = [
    "display_name",
    "patient_name",
    "address",
    "phone",
    "email",
    "mrn",
    "national_id",
];
const DATE_KEYS: [&str; 11] = [
    "date",
    "since",
    "until",
    "last",
    "on",
    "due",
    "started",
    "stopped",
    "effective",
    "accepted_at",
    "updated",
];

#[allow(clippy::unwrap_used)] // literal patterns
static DETECTORS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        ("email", Regex::new(r"[\w.+-]+@[\w-]+\.[\w.-]+").unwrap()),
        ("iban", Regex::new(r"\b[A-Z]{2}\d{2}(?:\s?[A-Z0-9]{4}){3,7}\b").unwrap()),
        ("nie", Regex::new(r"\b[XYZ]-?\d{7}-?[A-Z]\b").unwrap()),
        ("dni", Regex::new(r"\b\d{8}-?[A-Z]\b").unwrap()),
        ("ssn", Regex::new(r"\b\d{3}-\d{2}-\d{4}\b").unwrap()),
        ("nhs", Regex::new(r"\b\d{3}\s\d{3}\s\d{4}\b").unwrap()),
    ]
});
#[allow(clippy::unwrap_used)] // literal pattern
static ISO_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}(?:[T ][\d:.]+(?:Z|[+-]\d{2}:?\d{2})?)?$").unwrap());
/// An ISO date inside a longer string (`doc_2026-09-14_ab12cd34`, `LN-20260914-AL9`): dashed
/// anywhere, compact only between characters that are not letters, digits or `_`, so hashes, hex
/// handles and src ids never match.
#[allow(clippy::unwrap_used)] // literal pattern
static EMBEDDED_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:19|20)\d{2}-[01]\d-[0-3]\d|(?:^|[^0-9A-Za-z_])((?:19|20)\d{2}[01]\d[0-3]\d)(?:$|[^0-9A-Za-z_])")
        .unwrap()
});
#[allow(clippy::unwrap_used)] // literal pattern
static DIGIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d$").unwrap());
#[allow(clippy::unwrap_used)] // literal pattern
static BBOX_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[\d.]+ -?[\d.]+ -?[\d.]+ -?[\d.]+\t").unwrap());
#[allow(clippy::unwrap_used)] // literal pattern
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn strictness(mode: &str) -> Option<usize> {
    MODES.iter().position(|m| *m == mode)
}

/// A call may only ask for a stricter mode than its token's.
pub fn stricter(token_mode: &str, asked: Option<&str>) -> String {
    if let Some(a) = asked
        && let Some(s) = strictness(a)
        && s > strictness(token_mode).unwrap_or(1)
    {
        return a.to_string();
    }
    if strictness(token_mode).is_some() {
        token_mode.to_string()
    } else {
        "pseudonymous".into()
    }
}

/// Python's `\d` on one character (Unicode decimal digits).
fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || (!c.is_ascii() && DIGIT.is_match(c.encode_utf8(&mut [0; 4])))
}

/// Python's `\w` on one character.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_phone_class(c: char) -> bool {
    is_digit(c) || c.is_whitespace() || matches!(c, '(' | ')' | '.' | '-')
}

/// `(?<![\w.])\+?\d[\d\s().-]{7,}\d(?![\w.])`, matched as Python's backtracking engine does
/// (the regex crate has no lookaround). Returns (start, end) byte ranges, left to right.
fn phone_matches(text: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let byte_at = |i: usize| if i < n { chars[i].0 } else { text.len() };
    let free = |i: usize| i >= n || !(is_word(chars[i].1) || chars[i].1 == '.');
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if i > 0 && !free(i - 1) {
            i += 1;
            continue;
        }
        let mut p = i;
        if chars[p].1 == '+' {
            p += 1;
        }
        if p >= n || !is_digit(chars[p].1) {
            i += 1;
            continue;
        }
        let run_start = p + 1;
        let mut run_end = run_start;
        while run_end < n && is_phone_class(chars[run_end].1) {
            run_end += 1;
        }
        // the class run takes k >= 7 characters, then one digit, then no word char or dot
        let mut found = None;
        let max_k = run_end.saturating_sub(run_start);
        let mut k = max_k;
        while k >= 7 {
            let last = run_start + k;
            if last < n && is_digit(chars[last].1) && free(last + 1) {
                found = Some(last + 1);
                break;
            }
            if k == 7 {
                break;
            }
            k -= 1;
        }
        match found {
            Some(end) => {
                out.push((byte_at(i), byte_at(end)));
                i = end;
            }
            None => i += 1,
        }
    }
    out
}

/// `(?<!\w)NAME(?!\w)` case-insensitively, left to right without overlaps.
fn name_matches(re: &Regex, text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos <= text.len() {
        let Some(m) = re.find_at(text, pos) else { break };
        let before_ok = text[..m.start()].chars().next_back().is_none_or(|c| !is_word(c));
        let after_ok = text[m.end()..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok && m.end() > m.start() {
            out.push((m.start(), m.end()));
            pos = m.end();
        } else {
            pos = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

fn replace_ranges(text: &str, ranges: &[(usize, usize)], with: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for &(s, e) in ranges {
        out.push_str(&text[last..s]);
        out.push_str(&with(&text[s..e]));
        last = e;
    }
    out.push_str(&text[last..]);
    out
}

/// Scrub identifiers (email, IBAN, NIE, DNI, SSN, NHS, phone) and household names from free text.
pub fn scrub(text: &str, names: &[String]) -> String {
    let mut text = text.to_string();
    for (label, re) in DETECTORS.iter() {
        text = re.replace_all(&text, format!("[{label}]").as_str()).into_owned();
        if *label == "nhs" {
            // phone runs after nhs in Python's detector order: 9+ digits, so dates and lab values stay
            let ranges = phone_matches(&text);
            text = replace_ranges(&text, &ranges, |m| {
                if m.chars().filter(|c| is_digit(*c)).count() >= 9 {
                    "[phone]".into()
                } else {
                    m.to_string()
                }
            });
        }
    }
    for name in names.iter().filter(|n| !n.is_empty()) {
        let Ok(re) = Regex::new(&format!("(?i){}", regex::escape(name))) else {
            continue;
        };
        let ranges = name_matches(&re, &text);
        text = replace_ranges(&text, &ranges, |_| "[name]".into());
    }
    text
}

/// Scrub a page word layer (`x0 top x1 bottom<TAB>text` per line, from `get_document_page`) one
/// line's text at a time, so a phone run can never span a newline, a tab or a bbox. Any other text
/// is scrubbed whole.
fn scrub_untrusted(text: &str, names: &[String]) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.is_empty() || !lines.iter().all(|l| BBOX_LINE.is_match(l)) {
        return scrub(text, names);
    }
    let mut out = String::with_capacity(text.len());
    for line in lines {
        let prefix = BBOX_LINE.find(line).map_or(0, |m| m.end());
        let (body, nl) = line[prefix..]
            .strip_suffix('\n')
            .map_or((&line[prefix..], ""), |b| (b, "\n"));
        out.push_str(&line[..prefix]);
        out.push_str(&scrub(body, names));
        out.push_str(nl);
    }
    out
}

/// Full names and each part of 3+ letters, longest first, so 'Alex Rivera' goes before 'Alex'.
pub fn name_dictionary(full_names: &[String]) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for n in full_names.iter().filter(|n| !n.is_empty()) {
        parts.push(n.clone());
        parts.extend(SPACES.split(n).filter(|p| p.chars().count() >= 3).map(str::to_string));
    }
    parts.sort();
    parts.dedup();
    parts.sort_by_key(|p| std::cmp::Reverse(p.chars().count()));
    parts
}

fn parse_day(value: &str) -> Option<NaiveDate> {
    if value.contains('T') {
        let v = value.replace('Z', "+00:00");
        let date_part = v.split('T').next()?;
        // datetime.fromisoformat(...).date(): the date in the value's own offset
        crate::tools::parse_iso_datetime(&v)?;
        NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()
    } else {
        NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
    }
}

/// "12 days before as_of" for an ISO date or datetime; anything else stays as it is.
pub fn relative(value: &str, as_of: NaiveDate) -> String {
    let Some(d) = parse_day(value) else {
        return value.to_string();
    };
    let days = (as_of - d).num_days();
    match days {
        0 => "same day as as_of".into(),
        d if d > 0 => format!("{d} days before as_of"),
        d => format!("{} days after as_of", -d),
    }
}

pub fn age_band(age: Option<i32>) -> Option<String> {
    let age = age?;
    if age < 18 {
        return Some("0-17".into());
    }
    let lo = age.div_euclid(10) * 10;
    Some(format!("{lo}-{}", lo + 9))
}

fn v2_date_key(key: &str) -> bool {
    key.ends_with("_at")
        || key.ends_with("_date")
        || key.ends_with("_on")
        || matches!(
            key,
            "period_start" | "period_end" | "from" | "to" | "onset" | "abatement" | "occurred" | "performed"
        )
}

/// Whether `key` names an identifier: an agent passes its value back, so it is rewritten to a
/// stable token, never to a relative date.
fn id_key(key: &str) -> bool {
    key == "id" || key.ends_with("_id") || key.ends_with("_ids")
}

/// Keys that hold the release of shipped reference data (a ClinVar release, a rule pack version),
/// not a fact about the person: their dates stay as they are.
const REFERENCE_KEYS: [&str; 6] = [
    "db_versions",
    "facts_release",
    "release_from",
    "release_to",
    "rules_version",
    "clinvar",
];

/// Whether `value` is an analyte group that names a lab (`ldl_c@labnorte`): two slugs around one
/// `@`, so an email address (its domain has a dot) is not one.
fn names_lab(value: &str) -> bool {
    let slug = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    value
        .split_once('@')
        .is_some_and(|(name, lab)| slug(name) && slug(lab) && lab != ownhealth_core::issuer::NO_ISSUER_SLUG)
}

/// minimal mode: every date inside a string that is not itself a date field. An identifier keeps
/// its shape with the date replaced by `redacted` (`doc_redacted_ab12cd34` still opens the
/// document); any other text gets the date relative to as_of.
fn embedded_dates(value: &str, key: Option<&str>, as_of: NaiveDate) -> String {
    if !EMBEDDED_DATE.is_match(value) {
        return value.to_string();
    }
    let ident = key.is_some_and(id_key);
    if !ident && ISO_DATE.is_match(value) {
        return relative(value, as_of);
    }
    EMBEDDED_DATE
        .replace_all(value, |c: &regex::Captures<'_>| {
            let whole = &c[0];
            let date = c.get(1).map_or(whole, |m| m.as_str());
            let shown = if ident {
                "redacted".to_string()
            } else {
                let iso = if date.len() == 8 {
                    format!("{}-{}-{}", &date[..4], &date[4..6], &date[6..])
                } else {
                    date.to_string()
                };
                relative(&iso, as_of)
            };
            whole.replacen(date, &shown, 1)
        })
        .into_owned()
}

/// What one walk redacts: the mode, the day relative dates count from, the household names
/// untrusted text is scrubbed of, the v2 date and drop keys, and in minimal mode the profiles whose
/// slug (a first name) reads as the profile's opaque handle.
struct Lens<'a> {
    mode: &'a str,
    as_of: NaiveDate,
    names: &'a [String],
    v2: bool,
    profiles: &'a [(String, String)],
}

fn go(node: &Value, key: Option<&str>, lens: &Lens<'_>) -> Value {
    let mode = lens.mode;
    if is_untrusted(node) {
        if mode == "minimal" {
            return Value::Null;
        }
        let mut m = node.as_object().cloned().unwrap_or_default();
        if let Some(Value::String(t)) = m.get("text") {
            let s = scrub_untrusted(t, lens.names);
            m.insert("text".into(), Value::String(s));
        }
        return Value::Object(m);
    }
    match node {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if DROP_KEYS_PSEUDO.contains(&k.as_str()) || (lens.v2 && matches!(k.as_str(), "birth_date" | "country"))
                {
                    continue;
                }
                if PROVIDER_KEYS.contains(&k.as_str())
                    && !matches!(v, Value::Null | Value::Array(_) | Value::Number(_) | Value::Bool(_))
                {
                    let role = if ["lab", "provider", "provider_name"].contains(&k.as_str()) {
                        "lab"
                    } else {
                        "clinician"
                    };
                    out.insert(k.clone(), Value::String(role.into()));
                    continue;
                }
                if REFERENCE_KEYS.contains(&k.as_str()) && !matches!(v, Value::String(_)) {
                    out.insert(k.clone(), v.clone());
                    continue;
                }
                out.insert(k.clone(), go(v, Some(k), lens));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|v| go(v, key, lens)).collect()),
        Value::String(s) => {
            let shown = if mode == "minimal"
                && key.is_some_and(|k| DATE_KEYS.contains(&k) || (lens.v2 && v2_date_key(k)))
                && ISO_DATE.is_match(s)
            {
                relative(s, lens.as_of)
            } else if names_lab(s) {
                // the lab part of a group names the lab the provider keys already hide;
                // `name@provider` still names the analyte across every lab
                ownhealth_core::issuer::group_without_issuer(s)
            } else if mode == "minimal" && !key.is_some_and(|k| REFERENCE_KEYS.contains(&k)) {
                embedded_dates(s, key, lens.as_of)
            } else {
                s.clone()
            };
            Value::String(profile_slugs(shown, lens.profiles))
        }
        other => other.clone(),
    }
}

/// Whether `c` may sit inside a slug: a slug written in a longer string (a resource URI, an error
/// message) is a whole word of these.
fn slug_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// minimal mode: a granted profile's slug, as a whole value or a whole word of a longer string
/// (`ownhealth://profile/alex/status`, `Use one of: alex, lucia.`), reads as the profile's opaque
/// handle, which every input that takes a profile accepts. A slug shorter than 3 characters is
/// rewritten only as a whole value, as the name dictionary skips short parts, so a word like "me" in
/// other text stays.
fn profile_slugs(text: String, profiles: &[(String, String)]) -> String {
    let mut text = text;
    for (slug, handle) in profiles {
        if text == *slug {
            return handle.clone();
        }
        if slug.chars().count() < 3 || !text.contains(slug.as_str()) {
            continue;
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find(slug.as_str()) {
            let end = at + slug.len();
            let before_ok = rest[..at].chars().next_back().is_none_or(|c| !slug_char(c))
                && (at > 0 || out.chars().next_back().is_none_or(|c| !slug_char(c)));
            let after_ok = rest[end..].chars().next().is_none_or(|c| !slug_char(c));
            out.push_str(&rest[..at]);
            out.push_str(if before_ok && after_ok { handle } else { slug });
            rest = &rest[end..];
        }
        out.push_str(rest);
        text = out;
    }
    text
}

/// A redacted copy of `data` (the envelope's data block or any part of a response).
pub fn apply(data: Value, mode: &str, as_of: NaiveDate, names: &[String]) -> Value {
    redact(data, mode, as_of, names, false, &[])
}

pub(crate) fn apply_v2(data: Value, mode: &str, as_of: NaiveDate, names: &[String]) -> Value {
    redact(data, mode, as_of, names, true, &[])
}

/// [`apply`] or [`apply_v2`] that also writes each `(slug, handle)` of `profiles` as its handle in
/// minimal mode ([`crate::egress`]).
pub(crate) fn redact(
    data: Value,
    mode: &str,
    as_of: NaiveDate,
    names: &[String],
    v2: bool,
    profiles: &[(String, String)],
) -> Value {
    if mode == "full" {
        return data;
    }
    let profiles: &[(String, String)] = if mode == "minimal" { profiles } else { &[] };
    go(
        &data,
        None,
        &Lens {
            mode,
            as_of,
            names,
            v2,
            profiles,
        },
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn detectors_leave_dates_and_values_alone() {
        assert_eq!(scrub("LDL 97 mg/dL on 2026-09-14", &[]), "LDL 97 mg/dL on 2026-09-14");
        assert_eq!(scrub("IBAN ES91 2100 0418 4502 0005 1332", &[]), "IBAN [iban]");
        assert_eq!(stricter("full", Some("minimal")), "minimal");
        assert_eq!(stricter("minimal", Some("full")), "minimal");
        assert_eq!(stricter("weird", None), "pseudonymous");
        assert_eq!(age_band(Some(8)).as_deref(), Some("0-17"));
        assert_eq!(age_band(Some(47)).as_deref(), Some("40-49"));
    }

    #[test]
    fn page_word_lines_keep_their_boxes_and_values() {
        let text = "56 100 330 110\tHemoglobina 14,8 g/dL 13,5 - 17,5\n56 120 90 130\tLlame al +34 600 123 456\n";
        let wrapped = serde_json::json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": text});
        let day = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        let out = apply(wrapped, "pseudonymous", day, &[]);
        assert_eq!(
            out["text"],
            "56 100 330 110\tHemoglobina 14,8 g/dL 13,5 - 17,5\n56 120 90 130\tLlame al [phone]\n"
        );
    }

    #[test]
    fn scrub_matches_python() {
        // the expected strings are redact.scrub's output in Python 0.1.1
        let names = name_dictionary(&["Alex Rivera".into(), "Lucía Rivera".into()]);
        assert_eq!(
            scrub(
                "Alex Rivera asked: call me at +34 600 123 456 or alex.rivera@example.com, DNI 12345678Z.",
                &names
            ),
            "[name] asked: call me at [phone] or [email], DNI [dni]."
        );
        assert_eq!(
            scrub("tel 600-123-45 and 2026-09-14 12:30", &[]),
            "tel 600-123-45 and [phone]:30"
        );
        assert_eq!(
            scrub("x.600123456 y 600123456z (600) 123 4567", &[]),
            "x.600123456 y 600123456z ([phone]"
        );
        assert_eq!(
            scrub("ALEXANDRA met alex, Lucía.", &names),
            "ALEXANDRA met [name], [name]."
        );
    }

    #[test]
    fn minimal_mode_takes_dates_and_labs_out_of_ids_and_groups() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let data = serde_json::json!({
            "draw_id": "doc_2026-09-14_ab12cd34",
            "record_id": "LN-20260914-AL9",
            "group": "vitamin_d_25oh@labnorte",
            "note": "stale since 2026-09-14",
            "recorded_at": "2026-11-07T08:00:00Z",
            "src": "src_20260914_x",
            "sha256": "a20260914b2026",
        });
        let out = apply_v2(data.clone(), "minimal", as_of, &[]);
        assert_eq!(out["draw_id"], "doc_redacted_ab12cd34");
        assert_eq!(out["record_id"], "LN-redacted-AL9");
        assert_eq!(out["group"], "vitamin_d_25oh@provider");
        assert_eq!(out["note"], "stale since 54 days before as_of");
        assert_eq!(out["recorded_at"], "same day as as_of");
        assert_eq!(out["src"], "src_20260914_x");
        assert_eq!(out["sha256"], "a20260914b2026");
        let pseudo = apply(data.clone(), "pseudonymous", as_of, &[]);
        assert_eq!(pseudo["group"], "vitamin_d_25oh@provider");
        assert_eq!(pseudo["draw_id"], "doc_2026-09-14_ab12cd34");
        assert_eq!(apply(data.clone(), "full", as_of, &[]), data);
    }

    #[test]
    fn minimal_mode_writes_a_granted_slug_as_its_handle() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let profiles = vec![
            ("alex".to_string(), "profile_aa".to_string()),
            ("yo".to_string(), "profile_bb".to_string()),
        ];
        let data = serde_json::json!({
            "slug": "alex",
            "uri": "ownhealth://profile/alex/status",
            "fix": "Use one of: alex, yo.",
            "word": "alexandra and alex_2 and me-alex stay",
            "short": "yo",
            "text": "yo tengo",
        });
        let out = redact(data.clone(), "minimal", as_of, &[], false, &profiles);
        assert_eq!(out["slug"], "profile_aa");
        assert_eq!(out["uri"], "ownhealth://profile/profile_aa/status");
        assert_eq!(out["fix"], "Use one of: profile_aa, yo.");
        assert_eq!(out["word"], "alexandra and alex_2 and me-alex stay");
        assert_eq!(out["short"], "profile_bb");
        assert_eq!(out["text"], "yo tengo");
        // pseudonymous mode names a profile by its slug
        assert_eq!(redact(data.clone(), "pseudonymous", as_of, &[], false, &profiles), data);
    }

    #[test]
    fn relative_dates() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        assert_eq!(relative("2026-09-14", as_of), "54 days before as_of");
        assert_eq!(relative("2026-11-07T08:00:00Z", as_of), "same day as as_of");
        assert_eq!(relative("2026-11-09", as_of), "2 days after as_of");
        assert_eq!(relative("2026-11-07 08:00", as_of), "2026-11-07 08:00");
    }
}
