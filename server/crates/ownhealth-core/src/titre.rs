//! Shared serology dilution titre and comparator grammar.
//!
//! Re-exported from `ownhealth_normalize` (`parse_titre`, `normalize_comparator`, `ParsedTitre`,
//! `is_meaningful_text`) so manual entry, lab PDF import, and cross-source dedup share one parser.

use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// A parsed serology dilution titre such as `1/160`, `1:320`, `<1/80`, `≤ 1/40`, or `Positivo 1/320`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTitre {
    /// Folded qualitative prefix (`"positive"` or `"negative"`) when printed beside the titre.
    pub label: Option<&'static str>,
    /// Normalized ASCII comparator (`"<"`, `"<="`, `">"`, `">="`), or `None` for exact/`"="`.
    pub comparator: Option<&'static str>,
    /// Positive dilution denominator (`>= 1`; `1/0` is rejected).
    pub denominator: u64,
}

static FLAG_TAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(?:\*+|[↑↓]|\([hl+-]\)|\b[hl]\b)\s*$").expect("static regex"));

static BARE_TITRE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<op><=|>=|=<|=>|≤|≥|<|>|=)?\s*1\s*[/∶:]\s*(?P<den>[1-9]\d*)$").expect("static regex")
});

static LABELLED_TITRE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<label>negativ[oa]|negatiu|negative|negatif|neg|positiv[oa]|positiu|positive|positif|pos|no\s+reactiv[oa]|no\s+reactiu|non[- ]?reactive|nicht\s+reaktiv|non\s+reactif|non\s+reattiv[oa]|nao\s+reativ[oa]|reactiv[oa]|reactive|reaktiv|reactif|reactiu|reattiv[oa]|reativ[oa])\s*[: ]?\s*(?:(?P<lp>\()\s*)?(?P<op><=|>=|=<|=>|≤|≥|<|>|=)?\s*1\s*[/∶:]\s*(?P<den>[1-9]\d*)(?:\s*(?P<rp>\)))?$",
    )
    .expect("static regex")
});

fn fold_titre(s: &str) -> String {
    let stripped: String = s
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a comparator token (`<`, `<=`, `=<`, `≤`, `>`, `>=`, `=>`, `≥`) to ASCII.
pub fn normalize_comparator(s: &str) -> Option<&'static str> {
    match s.trim() {
        "<" => Some("<"),
        "<=" | "=<" | "≤" => Some("<="),
        ">" => Some(">"),
        ">=" | "=>" | "≥" => Some(">="),
        _ => None,
    }
}

fn label_code(folded_label: &str) -> &'static str {
    let l = folded_label.trim();
    if l.starts_with("neg")
        || l.starts_with("no ")
        || l.starts_with("non")
        || l.starts_with("nicht")
        || l.starts_with("nao")
    {
        "negative"
    } else {
        "positive"
    }
}

/// Parse a serology dilution titre (`1/160`, `1:320`, `<1/80`, `≤ 1/40`, `Positivo 1/320`, `Negativo (<1/80)`).
/// Rejects zero denominators (`1/0`), malformed comparators (`<>1/80`), unbalanced parens, and blank text.
pub fn parse_titre(printed: &str) -> Option<ParsedTitre> {
    let f = fold_titre(printed);
    let f = FLAG_TAIL.replace_all(&f, "");
    let s = f.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(m) = BARE_TITRE.captures(s) {
        let cmp = m.name("op").and_then(|o| normalize_comparator(o.as_str()));
        let den: u64 = m["den"].parse().ok()?;
        return Some(ParsedTitre {
            label: None,
            comparator: cmp,
            denominator: den,
        });
    }
    if let Some(m) = LABELLED_TITRE.captures(s) {
        if m.name("lp").is_some() != m.name("rp").is_some() {
            return None;
        }
        let cmp = m.name("op").and_then(|o| normalize_comparator(o.as_str()));
        let den: u64 = m["den"].parse().ok()?;
        return Some(ParsedTitre {
            label: Some(label_code(&m["label"])),
            comparator: cmp,
            denominator: den,
        });
    }
    None
}

/// True when `s` is neither blank nor punctuation-only (allowing standard symbolic lab signs `+`..`++++`, `-`).
pub fn is_meaningful_text(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if matches!(t, "-" | "+" | "++" | "+++" | "++++") {
        return true;
    }
    t.chars().any(char::is_alphanumeric)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_and_labelled_titres() {
        assert_eq!(
            parse_titre("1/160"),
            Some(ParsedTitre {
                label: None,
                comparator: None,
                denominator: 160
            })
        );
        assert_eq!(
            parse_titre("1:160"),
            Some(ParsedTitre {
                label: None,
                comparator: None,
                denominator: 160
            })
        );
        assert_eq!(
            parse_titre("<1/80"),
            Some(ParsedTitre {
                label: None,
                comparator: Some("<"),
                denominator: 80
            })
        );
        assert_eq!(
            parse_titre("≤ 1/40"),
            Some(ParsedTitre {
                label: None,
                comparator: Some("<="),
                denominator: 40
            })
        );
        assert_eq!(
            parse_titre("=1/80"),
            Some(ParsedTitre {
                label: None,
                comparator: None,
                denominator: 80
            })
        );
        assert_eq!(
            parse_titre("Positivo 1/320"),
            Some(ParsedTitre {
                label: Some("positive"),
                comparator: None,
                denominator: 320
            })
        );
        assert_eq!(
            parse_titre("Negativo (<1/80)"),
            Some(ParsedTitre {
                label: Some("negative"),
                comparator: Some("<"),
                denominator: 80
            })
        );
        assert_eq!(
            parse_titre("Positive: >= 1:80"),
            Some(ParsedTitre {
                label: Some("positive"),
                comparator: Some(">="),
                denominator: 80
            })
        );
    }

    #[test]
    fn rejects_invalid_titres_and_malformed_comparators() {
        assert_eq!(parse_titre("1/0"), None);
        assert_eq!(parse_titre("1:0"), None);
        assert_eq!(parse_titre("Positivo 1/0"), None);
        assert_eq!(parse_titre("<>1/80"), None);
        assert_eq!(parse_titre("><1/80"), None);
        assert_eq!(parse_titre("<<1/80"), None);
        assert_eq!(parse_titre("==1/80"), None);
        assert_eq!(parse_titre("Positivo (1/80"), None);
        assert_eq!(parse_titre("Positivo 1/80)"), None);
        assert_eq!(parse_titre(""), None);
        assert_eq!(parse_titre("   "), None);
        assert_eq!(parse_titre("---"), None);
        assert_eq!(parse_titre("120/80"), None);
    }

    #[test]
    fn rejects_blank_and_punctuation_only_text() {
        assert!(!is_meaningful_text(""));
        assert!(!is_meaningful_text("   "));
        assert!(!is_meaningful_text("..."));
        assert!(!is_meaningful_text("---"));
        assert!(!is_meaningful_text("/"));
        assert!(is_meaningful_text("-"));
        assert!(is_meaningful_text("+"));
        assert!(is_meaningful_text("+++"));
        assert!(is_meaningful_text("Negativo"));
        assert!(is_meaningful_text("1/160"));
    }
}
