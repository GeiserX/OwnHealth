//! A genome fact's phenotype term in the reader's language, for the texts a person reads (the drug
//! check, the medication badge, the doctor summary). The words live in `data/genome/phenotypes.yaml`,
//! one row per CPIC term. Facts, API fields, MCP fields and exports keep the term as written: only a
//! sentence or a title for a person passes through [`words`].
//!
//! ```text
//! words("Rapid Metabolizer", "es")     -> "Metabolizador rápido"
//! words("HLA-B*58:01 negative", "es")  -> "HLA-B*58:01 negativo"
//! words("Rapid Metabolizer", "en")     -> "Rapid Metabolizer"   (English keeps the term as written)
//! words("VKORC1 -1639 G/A", "es")      -> "VKORC1 -1639 G/A"    (no row: as written)
//! ```

use std::path::Path;
use std::sync::OnceLock;

use ownhealth_core::langs::{lang_or_default, lookup};
use serde_json::{Map, Value};

use crate::cited::{self, CitedError, CitedFile};

pub const FILE: &str = "phenotypes.yaml";
const SHIPPED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../data/genome/phenotypes.yaml"
));

/// The shipped file, checked by the cited loader (every registry language, the wording lint).
pub fn shipped() -> Result<&'static CitedFile, &'static CitedError> {
    static FILE_DOC: OnceLock<Result<CitedFile, CitedError>> = OnceLock::new();
    FILE_DOC
        .get_or_init(|| cited::load_bytes(Path::new(FILE), SHIPPED.as_bytes()))
        .as_ref()
}

/// The row key of a term: lower case, words joined by `_`.
pub fn key(term: &str) -> String {
    term.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join("_")
}

fn rows() -> Option<&'static Map<String, Value>> {
    shipped().ok()?.doc.get("templates")?.as_object()
}

fn row_text(key: &str, lang: &str) -> Option<&'static str> {
    let row = rows()?.get(key)?.as_object()?;
    lookup(lang, |l| {
        row.get(l).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
    })
}

/// The term in `lang`: its row's text, an allele result with its last word translated, or the term
/// as written. English always keeps the term as written.
pub fn words(term: &str, lang: &str) -> String {
    let lang = lang_or_default(lang);
    if lang == "en" {
        return term.to_string();
    }
    if let Some(s) = row_text(&key(term), lang) {
        return s.to_string();
    }
    let trimmed = term.trim();
    if let Some((allele, last)) = trimmed.rsplit_once(char::is_whitespace)
        && matches!(last.to_lowercase().as_str(), "positive" | "negative")
        && let Some(s) = row_text(&last.to_lowercase(), lang)
    {
        return format!("{} {s}", allele.trim_end());
    }
    term.to_string()
}

/// [`words`] for an optional term (a fact without one stays without one).
pub fn words_opt(term: Option<&str>, lang: &str) -> Option<String> {
    term.map(|t| words(t, lang))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_term_reads_in_the_reader_language_and_english_keeps_it_as_written() {
        assert_eq!(words("Rapid Metabolizer", "es"), "Metabolizador rápido");
        assert_eq!(words("rapid  metabolizer", "es"), "Metabolizador rápido");
        assert_eq!(words("Decreased Function", "de"), "Verminderte Funktion");
        assert_eq!(words("No Result", "fr"), "Aucun résultat");
        assert_eq!(words("Rapid Metabolizer", "en"), "Rapid Metabolizer");
        assert_eq!(words("intermediate metabolizer", "en"), "intermediate metabolizer");
    }

    #[test]
    fn an_allele_result_keeps_the_allele_and_a_term_with_no_row_stays_as_written() {
        assert_eq!(words("HLA-B*58:01 negative", "es"), "HLA-B*58:01 negativo");
        assert_eq!(words("HLA-B*57:01 positive", "ca"), "HLA-B*57:01 positiu");
        assert_eq!(words("VKORC1 -1639 G/A", "es"), "VKORC1 -1639 G/A");
        assert_eq!(words("negative", "es"), "negativo");
        assert_eq!(words_opt(None, "es"), None);
    }
}
