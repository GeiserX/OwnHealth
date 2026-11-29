//! A genome fact's phenotype term in the reader's language, for the texts a person reads (the drug
//! check, the medication badge, the doctor summary). The words live in `data/genome/phenotypes.yaml`,
//! one row per CPIC term. Facts, API fields, MCP fields and exports keep the term as written: only a
//! sentence or a title for a person passes through [`words`].
//!
//! ```text
//! words("Rapid Metabolizer", "es")     -> "Metabolizador rápido"
//! words("HLA-B*58:01 negative", "es")  -> "HLA-B*58:01 negativo"
//! words("Rapid Metabolizer", "en")     -> "Rapid Metabolizer"   (the English row is CPIC's term)
//! words("VKORC1 -1639 G/A", "es")      -> "VKORC1 -1639 G/A"    (no row: as written)
//! short(Some("Intermediate Metabolizer"), "en") -> "IM"   (CPIC's initials)
//! short(Some("Intermediate Metabolizer"), "es") -> "Metabolizador intermedio"
//! ```

use std::path::Path;
use std::sync::OnceLock;

use ownhealth_core::langs::{lang_or_default, lookup};
use serde_json::{Map, Value};

use crate::cited::{self, CitedError, CitedFile};

pub const FILE: &str = "phenotypes.yaml";

/// The language CPIC writes its terms in, so the language of their initials ("IM").
const CPIC_LANG: &str = "en";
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

/// The row key of a term: lower case, words joined by `_` ("Non-carrier" -> `non_carrier`).
pub fn key(term: &str) -> String {
    term.split_whitespace()
        .map(|w| w.to_lowercase().replace('-', "_"))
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
/// as written. The English rows are CPIC's terms, so English reads CPIC's words.
pub fn words(term: &str, lang: &str) -> String {
    let lang = lang_or_default(lang);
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

/// The short form of a term on a chip: CPIC's initials ("Likely Poor Metabolizer" -> "PM") for a term
/// with a row while the reader's words are CPIC's own, else the words in full, because the initials
/// are English and a term with no row has none to stand for.
pub fn short(term: Option<&str>, lang: &str) -> String {
    let Some(term) = term else {
        return String::new();
    };
    let w = words(term, lang);
    if row_text(&key(term), CPIC_LANG).is_none() || w != words(term, CPIC_LANG) {
        return w;
    }
    term.split_whitespace()
        .filter(|w| !["likely", "possible"].contains(&w.to_lowercase().as_str()))
        .filter_map(|w| w.chars().next())
        .flat_map(char::to_uppercase)
        .collect()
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
        assert_eq!(words("intermediate metabolizer", "en"), "Intermediate Metabolizer");
        // G6PD's calls and a carrier result; a hyphen joins words like a space does
        assert_eq!(words("Normal", "es"), "Actividad normal");
        assert_eq!(words("Variable", "de"), "Variable Aktivität");
        assert_eq!(words("Non-carrier", "es"), "No portador");
        assert_eq!(words("non carrier", "fr"), "Non porteur");
        assert_eq!(words("Carrier", "it"), "Portatore");
    }

    #[test]
    fn the_short_form_is_cpic_initials_only_while_the_words_are_cpic_words() {
        assert_eq!(short(Some("Intermediate Metabolizer"), "en"), "IM");
        assert_eq!(short(Some("Likely Poor Metabolizer"), "en"), "PM");
        assert_eq!(short(Some("Decreased Function"), "es"), "Función disminuida");
        assert_eq!(short(Some("Decreased Function"), "de"), "Verminderte Funktion");
        assert_eq!(short(None, "es"), "");
        // a term with no row keeps its words in every language, never made-up initials
        assert_eq!(short(Some("VKORC1 -1639 G/A"), "es"), "VKORC1 -1639 G/A");
        assert_eq!(short(Some("VKORC1 -1639 G/A"), "en"), "VKORC1 -1639 G/A");
        assert_eq!(short(Some("HLA-B*58:01 positive"), "en"), "HLA-B*58:01 positive");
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
