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
/// An ISO date inside a longer string, or a dated document handle.
/// Check the patterns together at router startup, before accepting any requests.
struct Patterns {
    date: Regex,
    document: Regex,
    uuid_tail: Regex,
    uuid: Regex,
}

static PATTERNS: LazyLock<Result<Patterns, regex::Error>> = LazyLock::new(|| {
    Ok(Patterns {
        date: Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2}|(?-u:\b[0-9]{8}\b)")?,
        document: Regex::new(r"\bdoc_[0-9]{4}-[0-9]{2}-[0-9]{2}_([0-9a-f]{8})\b")?,
        uuid_tail: Regex::new(r"^-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b")?,
        uuid: Regex::new(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b")?,
    })
});

pub(crate) fn check_patterns() -> Result<(), &'static regex::Error> {
    PATTERNS.as_ref().map(|_| ())
}

fn is_release(value: &Value) -> bool {
    value.as_str().is_some_and(ownhealth_genome::forms::is_release)
}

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
    scrub_lists(text, &[names.to_vec()])
}

/// What one list replaces in `text`. Each name is looked for in what the names before it left, as when they are replaced
/// in turn. A find that takes in an earlier "[name]" covers all that the earlier one stands for.
fn places(text: &str, names: &[String]) -> Vec<(usize, usize)> {
    let mut left = text.to_string();
    // for each byte of `left`, the part of `text` it comes from
    let mut origin: Vec<(usize, usize)> = (0..text.len()).map(|i| (i, i + 1)).collect();
    let mut found = Vec::new();
    for name in names.iter().filter(|n| !n.is_empty()) {
        let Ok(re) = Regex::new(&format!("(?i){}", regex::escape(name))) else {
            continue;
        };
        for (start, end) in name_matches(&re, &left).into_iter().rev() {
            let whole = (origin[start].0, origin[end - 1].1);
            left.replace_range(start..end, "[name]");
            origin.splice(start..end, [whole; "[name]".len()]);
            found.push(whole);
        }
    }
    found
}

/// [`scrub`] with more lists. The names of one list are replaced in turn. With more, each list looks at the same text and
/// finds that overlap are replaced as one: a name of one list must not break up a name of another and leave a part of it.
fn scrub_lists(text: &str, lists: &[Vec<String>]) -> String {
    let mut text = text.to_string();
    for (label, re) in DETECTORS.iter() {
        text = re.replace_all(&text, format!("[{label}]").as_str()).into_owned();
        if *label == "nhs" {
            // phone runs after nhs in Python's detector order: 9+ digits, so dates and lab values stay;
            // match only the text between UUIDs, so an embedded ID or link stays whole and a phone
            // right next to one is still caught on its own
            let uuids: Vec<(usize, usize)> = PATTERNS
                .as_ref()
                .map(|p| p.uuid.find_iter(&text).map(|m| (m.start(), m.end())).collect())
                .unwrap_or_default();
            let mut ranges = Vec::new();
            let mut from = 0;
            for (us, ue) in uuids.into_iter().chain([(text.len(), text.len())]) {
                ranges.extend(
                    phone_matches(&text[from..us])
                        .into_iter()
                        .map(|(s, e)| (from + s, from + e)),
                );
                from = ue;
            }
            text = replace_ranges(&text, &ranges, |m| {
                if m.chars().filter(|c| is_digit(*c)).count() >= 9 {
                    "[phone]".into()
                } else {
                    m.to_string()
                }
            });
        }
    }
    if let [names] = lists {
        for name in names.iter().filter(|n| !n.is_empty()) {
            let Ok(re) = Regex::new(&format!("(?i){}", regex::escape(name))) else {
                continue;
            };
            let ranges = name_matches(&re, &text);
            text = replace_ranges(&text, &ranges, |_| "[name]".into());
        }
        return text;
    }
    let mut found: Vec<(usize, usize)> = lists.iter().flat_map(|names| places(&text, names)).collect();
    found.sort_unstable();
    found.dedup_by(|next, last| {
        let overlap = next.0 < last.1;
        if overlap {
            last.1 = last.1.max(next.1);
        }
        overlap
    });
    replace_ranges(&text, &found, |_| "[name]".into())
}

/// Scrub a page word layer (`x0 top x1 bottom<TAB>text` per line, from `get_document_page`) one
/// line's text at a time, so a phone run can never span a newline, a tab or a bbox. Any other text
/// is scrubbed whole.
fn scrub_untrusted(text: &str, names: &[Vec<String>]) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.is_empty() || !lines.iter().all(|l| BBOX_LINE.is_match(l)) {
        return scrub_lists(text, names);
    }
    let mut out = String::with_capacity(text.len());
    for line in lines {
        let prefix = BBOX_LINE.find(line).map_or(0, |m| m.end());
        let (body, nl) = line[prefix..]
            .strip_suffix('\n')
            .map_or((&line[prefix..], ""), |b| (b, "\n"));
        out.push_str(&line[..prefix]);
        out.push_str(&scrub_lists(body, names));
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
    relative_day(d, as_of)
}

fn relative_day(d: NaiveDate, as_of: NaiveDate) -> String {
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

/// The reference databases whose release `db_versions` may name. The object is copied from an
/// imported genome dataset, so outside full mode only these keys, each with a release-shaped value,
/// pass untouched; any other entry is dropped.
pub(crate) const KNOWN_DB_VERSIONS: [&str; 19] = [
    "acmg_sf",
    "alphamissense",
    "cadd",
    "clinvar",
    "cpic",
    "dbnsfp",
    "dbsnp",
    "dbvar",
    "ensembl",
    "gencode",
    "gnomad",
    "hpo",
    "omim",
    "pharmcat",
    "pharmcat_data",
    "pharmgkb",
    "revel",
    "spliceai",
    "vep",
];

/// The entries of a `db_versions` object that name a known database's release, and the content hash
/// of the bundled CPIC snapshot (`cpic_sha256`, 64 hex digits: a hash of shipped data, nothing personal).
fn known_releases(versions: &Map<String, Value>) -> Map<String, Value> {
    let hash = |v: &Value| {
        v.as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    versions
        .iter()
        .filter(|(k, v)| {
            (KNOWN_DB_VERSIONS.contains(&k.as_str()) && is_release(v)) || (k.as_str() == "cpic_sha256" && hash(v))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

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
    // an opaque UUID (a transfer_id) is passed back as it is; its first group can read as a date
    if value.len() == 36 && uuid::Uuid::try_parse(value).is_ok() {
        return value.to_string();
    }
    let Ok(patterns) = PATTERNS.as_ref() else {
        return "redacted".into();
    };
    let handles = patterns.document.replace_all(value, "doc_redacted_$1");
    let value = handles.as_ref();
    let ident = key.is_some_and(id_key);
    if !ident
        && ISO_DATE.is_match(value)
        && let Some(date) = value.get(..10)
    {
        return relative(date, as_of);
    }
    patterns
        .date
        .replace_all(value, |c: &regex::Captures<'_>| {
            let Some(m) = c.get(0) else {
                return String::new();
            };
            let date = m.as_str();
            if date.len() == 8 && patterns.uuid_tail.is_match(&value[m.end()..]) {
                return date.to_string();
            }
            let format = if date.len() == 8 { "%Y%m%d" } else { "%Y-%m-%d" };
            match NaiveDate::parse_from_str(date, format) {
                Err(_) => date.to_string(),
                Ok(_) if ident => "redacted".into(),
                Ok(day) => relative_day(day, as_of),
            }
        })
        .into_owned()
}

/// What one walk redacts: the mode, the day relative dates count from, the lists of household names
/// untrusted text is scrubbed of, the v2 date and drop keys, and in minimal mode the profiles whose
/// slug (a first name) reads as the profile's opaque handle in a field that names a profile.
struct Lens<'a> {
    mode: &'a str,
    as_of: NaiveDate,
    names: &'a [Vec<String>],
    v2: bool,
    profiles: &'a [(String, String)],
}

fn walk_map(map: &Map<String, Value>, lens: &Lens<'_>, envelope: bool) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in map {
        if envelope && matches!(k.as_str(), "as_of" | "generated_at" | "next_cursor") {
            out.insert(k.clone(), v.clone());
            continue;
        }
        if DROP_KEYS_PSEUDO.contains(&k.as_str()) || (lens.v2 && matches!(k.as_str(), "birth_date" | "country")) {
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
        if k == "db_versions"
            && let Value::Object(versions) = v
        {
            out.insert(k.clone(), Value::Object(known_releases(versions)));
            continue;
        }
        if lens.mode == "minimal"
            && matches!(k.as_str(), "facts_release" | "release_from" | "release_to")
            && !is_release(v)
            && !v.is_null()
        {
            out.insert(k.clone(), Value::String("redacted".into()));
            continue;
        }
        out.insert(k.clone(), go(v, Some(k), lens));
    }
    out
}

/// Only the top-level clock and cursor are exempt from the ordinary field rules.
pub(crate) fn envelope(
    map: Map<String, Value>,
    mode: &str,
    as_of: NaiveDate,
    names: &[Vec<String>],
    v2: bool,
    profiles: &[(String, String)],
) -> Map<String, Value> {
    if mode == "full" {
        return map;
    }
    walk_map(
        &map,
        &Lens {
            mode,
            as_of,
            names,
            v2,
            profiles,
        },
        true,
    )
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
        Value::Object(map) => Value::Object(walk_map(map, lens, false)),
        Value::Array(a) => Value::Array(a.iter().map(|v| go(v, key, lens)).collect()),
        Value::String(s) => {
            if let Some(handle) = granted_handle(s, key, lens.profiles) {
                return Value::String(handle.to_owned());
            }
            let shown = if mode == "minimal"
                && key.is_some_and(|k| DATE_KEYS.contains(&k) || (lens.v2 && v2_date_key(k)))
                && ISO_DATE.is_match(s)
            {
                relative(s.get(..10).unwrap_or(s), lens.as_of)
            } else if names_lab(s) {
                // the lab part of a group names the lab the provider keys already hide;
                // `name@provider` still names the analyte across every lab
                ownhealth_core::issuer::group_without_issuer(s)
            } else if mode == "minimal" && !key.is_some_and(|k| REFERENCE_KEYS.contains(&k)) {
                embedded_dates(s, key, lens.as_of)
            } else {
                s.clone()
            };
            Value::String(shown)
        }
        other => other.clone(),
    }
}

/// Fields whose value names a profile.
const PROFILE_KEYS: [&str; 3] = ["profile", "slug", "profile_slug"];

/// minimal mode, as a second line behind the sites that name a profile by its handle already
/// (resources, refusals, the envelope): a granted profile's slug as the whole value of a field
/// that names a profile reads as its handle. Nothing else is rewritten: a slug may be any word
/// ("may", "lab", "day") or two letters, so searching text for it would change other words and
/// tell the agent the name.
fn granted_handle<'p>(value: &str, key: Option<&str>, profiles: &'p [(String, String)]) -> Option<&'p str> {
    if !key.is_some_and(|k| PROFILE_KEYS.contains(&k)) {
        return None;
    }
    profiles
        .iter()
        .find(|(slug, _)| slug == value)
        .map(|(_, handle)| handle.as_str())
}

/// A redacted copy of `data` (the envelope's data block or any part of a response).
pub fn apply(data: Value, mode: &str, as_of: NaiveDate, names: &[String]) -> Value {
    redact(data, mode, as_of, &[names.to_vec()], false, &[])
}

#[cfg(test)]
fn apply_v2(data: Value, mode: &str, as_of: NaiveDate, names: &[String]) -> Value {
    redact(data, mode, as_of, &[names.to_vec()], true, &[])
}

/// [`apply`] with optional v2 fields that also writes each `(slug, handle)` of `profiles` as its handle in
/// a field that names a profile, in minimal mode ([`crate::egress`]).
pub(crate) fn redact(
    data: Value,
    mode: &str,
    as_of: NaiveDate,
    names: &[Vec<String>],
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

    /// Somebody gets another name while a call runs, and a text has both names in each other.
    #[test]
    fn a_name_of_one_list_does_not_break_up_a_name_of_the_other() {
        let before = name_dictionary(&["Anne-Marie".into()]);
        let after = name_dictionary(&["Marie Williams".into()]);
        let text = "Anne-Marie Williams, marie, ANNE-MARIE.";
        assert_eq!(scrub(text, &before), "[name] Williams, marie, [name].");
        assert_eq!(scrub(text, &after), "Anne-[name], [name], ANNE-[name].");
        for lists in [[before.clone(), after.clone()], [after, before]] {
            assert_eq!(scrub_lists(text, &lists), "[name], [name], [name].");
        }
        // a name can hold "[name]", and then it also fits what an earlier name left
        let before = name_dictionary(&["Christopher".into(), "Li [Name]".into()]);
        let after = name_dictionary(&["Chris".into(), "Li [Name]".into()]);
        assert_eq!(scrub("Li Christopher", &before), "[name]");
        for lists in [[before.clone(), after.clone()], [after, before]] {
            assert_eq!(scrub_lists("Li Christopher", &lists), "[name]");
        }
        // names of one list that overlap each other: the longer one first, and then what is left
        let names = name_dictionary(&["Ana Maria".into(), "Maria Lopez".into()]);
        assert_eq!(scrub("Ana Maria Lopez", &names), "[name] [name]");
        assert_eq!(scrub_lists("Ana Maria Lopez", &[names.clone(), names]), "[name] [name]");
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
    fn minimal_mode_writes_a_granted_slug_as_its_handle_only_where_a_field_names_a_profile() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let profiles = vec![
            ("alex".to_string(), "profile_aa".to_string()),
            ("yo".to_string(), "profile_bb".to_string()),
            ("may".to_string(), "profile_cc".to_string()),
            ("lab".to_string(), "profile_dd".to_string()),
        ];
        let data = serde_json::json!({
            "slug": "alex",
            "profile": "yo",
            "profile_slug": "may",
            "kind": "lab",
            "description": "Profiles this token may read.",
            "uri": "ownhealth://profile/alex/status",
            "word": "yo tengo",
            "short": "yo",
            "items": [{"profile": "lab", "kind": "lab"}],
        });
        let out = redact(data.clone(), "minimal", as_of, &[], false, &profiles);
        assert_eq!(out["slug"], "profile_aa");
        assert_eq!(out["profile"], "profile_bb");
        assert_eq!(out["profile_slug"], "profile_cc");
        assert_eq!(out["items"][0]["profile"], "profile_dd");
        // any other field keeps its words: the sites that name a profile name it by its handle
        for key in ["kind", "description", "uri", "word", "short"] {
            assert_eq!(out[key], data[key], "{key}");
        }
        assert_eq!(out["items"][0]["kind"], "lab");
        // pseudonymous mode names a profile by its slug
        assert_eq!(redact(data.clone(), "pseudonymous", as_of, &[], false, &profiles), data);
    }

    #[test]
    fn minimal_mode_keeps_a_uuid_whose_first_group_reads_as_a_date() {
        let day = NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let uuid = "20260914-1234-4000-8000-123456789abc";
        let out = apply(
            serde_json::json!({"transfer_id": uuid, "id": uuid, "report_id": "rep-20260914", "note": "seen 20260914"}),
            "minimal",
            day,
            &[],
        );
        assert_eq!(out["transfer_id"], uuid, "{out}");
        assert_eq!(out["id"], uuid, "{out}");
        // a compact date in any other identifier or text is still masked
        assert_eq!(out["report_id"], "rep-redacted", "{out}");
        assert_ne!(out["note"], "seen 20260914", "{out}");
    }

    #[test]
    fn minimal_mode_keeps_embedded_uuid_in_review_url_and_redacts_plain_compact_date() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let review_url = "https://example.invalid/import-review?item=20180312-1111-4111-8111-111111111111";
        let doc_url = "https://example.invalid/import-review?doc=20180312-1111-4111-8111-111111111111&page=1";
        let out = apply(
            serde_json::json!({
                "review_url": review_url,
                "doc_url": doc_url,
                "note": "recorded 20180312 in clinic",
                "not_a_uuid": "20180312-1111-4111-8111-111111111111extra",
            }),
            "minimal",
            day,
            &[],
        );
        assert_eq!(out["review_url"], review_url, "{out}");
        assert_eq!(out["doc_url"], doc_url, "{out}");
        assert_eq!(out["note"], "recorded 3198 days before as_of in clinic", "{out}");
        assert_eq!(
            out["not_a_uuid"], "3198 days before as_of-1111-4111-8111-111111111111extra",
            "{out}"
        );
    }

    #[test]
    fn scrub_keeps_embedded_uuid_intact_while_scrubbing_phone() {
        let text = "review https://example.invalid/import-review?item=20180312-1111-4111-8111-111111111111 or call +34 600 123 456";
        assert_eq!(
            scrub(text, &[]),
            "review https://example.invalid/import-review?item=20180312-1111-4111-8111-111111111111 or call [phone]"
        );
    }

    #[test]
    fn scrub_keeps_uuid_whole_when_a_phone_follows_it_directly() {
        let text = "review https://example.invalid/import-review?item=20180312-1111-4111-8111-111111111111 600 123 456";
        assert_eq!(
            scrub(text, &[]),
            "review https://example.invalid/import-review?item=20180312-1111-4111-8111-111111111111 [phone]"
        );
    }

    #[test]
    fn minimal_mode_takes_any_year_out_of_a_document_handle() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let data = serde_json::json!({
            "doc_id": "doc_1899-12-31_ab12cd34",
            "draw_id": "doc_2150-01-02_00ff00ff",
            "based_on": ["doc_0999-06-30_12345678"],
            "note": "read doc_1850-03-04_abcdef01 again",
        });
        let out = apply_v2(data, "minimal", as_of, &[]);
        assert_eq!(out["doc_id"], "doc_redacted_ab12cd34");
        assert_eq!(out["draw_id"], "doc_redacted_00ff00ff");
        assert_eq!(out["based_on"][0], "doc_redacted_12345678");
        assert_eq!(out["note"], "read doc_redacted_abcdef01 again");
    }

    #[test]
    fn the_source_of_a_guidance_text_is_redacted_as_src_is() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        for id in ["src_g_ea014b2381_k7m2p9qx", "doc_2026-03-14_ab12cd34"] {
            let data = serde_json::json!({"src": id, "guidance_src": id});
            for mode in MODES {
                for out in [
                    apply(data.clone(), mode, as_of, &[]),
                    apply_v2(data.clone(), mode, as_of, &[]),
                ] {
                    assert_eq!(out["guidance_src"], out["src"], "{mode} {id}");
                    assert_eq!(
                        out["src"] == id,
                        mode != "minimal" || id.starts_with("src_g_"),
                        "{mode} {id}"
                    );
                }
            }
        }
    }

    #[test]
    fn only_known_release_versions_pass_untouched() {
        let as_of = NaiveDate::from_ymd_opt(2026, 11, 7).unwrap();
        let hash = "ab".repeat(32);
        let data = serde_json::json!({
            "db_versions": {
                "clinvar": "2026-10-28",
                "cpic": "2026-09",
                "cpic_sha256": hash,
                "acmg_sf": "v3.3",
                "pharmcat": "2.13.0",
                "collected": "2026-03-14",
                "cpic_sha256_note": "Alex Rivera",
                "operator": "Alex Rivera",
                "gnomad": "Alex Rivera 2026-03-14",
            },
        });
        let kept = serde_json::json!({
            "clinvar": "2026-10-28",
            "cpic": "2026-09",
            "cpic_sha256": hash,
            "acmg_sf": "v3.3",
            "pharmcat": "2.13.0",
        });
        for mode in ["minimal", "pseudonymous"] {
            assert_eq!(apply(data.clone(), mode, as_of, &[])["db_versions"], kept, "{mode}");
        }
        assert_eq!(apply(data.clone(), "full", as_of, &[]), data);
    }

    #[test]
    fn envelope_exempts_only_its_own_clock_and_cursor() {
        let day = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
        let input = serde_json::json!({
            "generated_at": "1899-12-31T08:00:00Z",
            "as_of": "1900-01-01",
            "next_cursor": "page-18991231",
            "data": {"as_of": "1899-12-31", "generated_at": "1899-12-31T08:00:00Z"},
            "record_id": "LN-18991231-21000101",
            "invalid_id": "LN-19000229",
            "src": "src_18991231_x",
            "hash": "a21000101b",
        });
        let out = envelope(input.as_object().unwrap().clone(), "minimal", day, &[], true, &[]);
        assert!(out.keys().eq(input.as_object().unwrap().keys()));
        for key in ["generated_at", "as_of", "next_cursor", "invalid_id", "src", "hash"] {
            assert_eq!(out[key], input[key], "{key}");
        }
        for key in ["as_of", "generated_at"] {
            assert_eq!(out["data"][key], "1 days before as_of");
        }
        assert_eq!(out["record_id"], "LN-redacted-redacted");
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
