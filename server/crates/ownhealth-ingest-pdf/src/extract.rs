//! PDF bytes -> classification and candidate rows, with no database (`ingest/pdf/extract.py`; the
//! eval uses this too).
//!
//! Order per page (ingestion.md 7): the vendor template when its fingerprint matched and the page has
//! its header, the generic table rules otherwise. A page without a usable text layer is `pending`:
//! no OCR, it waits for agent-assisted extraction or manual entry.

use ownhealth_core::Result;
use ownhealth_core::acceptance::Check;
use sha2::{Digest, Sha256};

use crate::classify::{Classification, SPANISH_LOCALE, classify, classify_with_language_margin};
use crate::py::py_round3;
use crate::tables::{GENERIC, Row, TableSpec, extract_page, infer_unlabelled_table};
use crate::templates::{Template, load_templates, match_template};
use crate::textlayer::{ENGINE, ENGINE_VERSION, PdfModel, read_pdf};

/// Bump when extraction code changes what it reads; part of the run's config hash.
pub const CODE_VERSION: &str = "b-11";

#[derive(Debug, Clone, PartialEq)]
pub struct PageRows {
    // A page can have both a rules-based and a template-based table.
    pub page_no: i32,
    pub spec: TableSpec,
    pub rows: Vec<Row>,
    /// Override the report locale for a clearly Spanish table if there is no template.
    pub locale: Option<&'static str>,
    language: Option<&'static str>,
}

impl PageRows {
    /// Flag a value or reference bound that can be read as a decimal or a grouped number.
    pub fn separator_check(&self, row: &Row, report_locale: &str) -> Option<Check> {
        let language = self.language.filter(|language| *language != report_locale)?;
        let value: String = row
            .text("value")
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '\'')
            .collect();
        let field = if has_three_digit_separator(&value) {
            "value"
        } else if has_three_digit_separator(row.text("ref_range")) {
            "range"
        } else {
            return None;
        };
        Some(Check {
            detail: Some(format!(
                "the page language ({language}) and report locale ({report_locale}) disagree on the separator"
            )),
            ..Check::fail(field, "ambiguous_separator")
        })
    }
}

fn has_three_digit_separator(printed: &str) -> bool {
    printed
        .split(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .any(|token| {
            token
                .split_once(['.', ','])
                .is_some_and(|(_, fraction)| fraction.len() == 3 && fraction.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub pdf: PdfModel,
    pub cls: Classification,
    pub(crate) trusted_cls: Option<Classification>,
    pub template: Option<Template>,
    pub template_score: f64,
    pub pages: Vec<PageRows>,
    /// no usable text layer
    pub pending_pages: Vec<i32>,
    /// No lab table found or inferred columns need review for missing rows.
    pub no_table_pages: Vec<i32>,
}

impl Extraction {
    pub fn extractor(&self) -> &str {
        self.template
            .as_ref()
            .map_or(GENERIC.extractor.as_str(), |t| t.spec.extractor.as_str())
    }

    pub fn extractor_version(&self) -> &str {
        self.template
            .as_ref()
            .map_or(GENERIC.version.as_str(), |t| t.version.as_str())
    }

    pub fn config_hash(&self) -> Vec<u8> {
        let tpl = self.template.as_ref().map_or("generic", |t| t.sha256.as_str());
        let key = format!("{CODE_VERSION}|{ENGINE}{ENGINE_VERSION}|{tpl}");
        Sha256::digest(key.as_bytes()).to_vec()
    }

    pub fn locale(&self) -> &str {
        if let Some(t) = &self.template {
            return &t.locale;
        }
        match self.cls.language.as_deref() {
            Some(l @ ("es" | "en" | "de" | "fr")) => l,
            _ => "en",
        }
    }

    pub fn results(&self) -> Vec<(&TableSpec, &Row)> {
        self.rows_with_locale("result")
            .map(|(page, row, _)| (&page.spec, row))
            .collect()
    }

    pub fn pending(&self) -> Vec<&Row> {
        self.rows_with_locale("pending").map(|(_, row, _)| row).collect()
    }

    pub(crate) fn rows_with_locale(&self, kind: &'static str) -> impl Iterator<Item = (&PageRows, &Row, &str)> {
        self.pages.iter().flat_map(move |p| {
            let lang = p.locale.unwrap_or_else(|| self.locale());
            p.rows.iter().filter(move |r| r.kind == kind).map(move |r| (p, r, lang))
        })
    }
}

pub fn extract(data: &[u8]) -> Result<Extraction> {
    extract_model(read_pdf(data)?)
}

/// `extract` on a page model already read: the text layer, or pages lane C read with OCR.
pub fn extract_model(pdf: PdfModel) -> Result<Extraction> {
    extract_with_templates(pdf, load_templates()?)
}

fn extract_with_templates(pdf: PdfModel, templates: &[Template]) -> Result<Extraction> {
    let head_lines: Vec<String> = pdf
        .pages
        .iter()
        .take(2)
        .flat_map(|p| p.table_text().lines().map(String::from).collect::<Vec<_>>())
        .collect();
    let table_guess = classify(&head_lines);
    let (mut cls, trusted_cls, fingerprint_text) = if pdf.has_uncertain_visibility() {
        let trusted_lines: Vec<_> = pdf
            .pages
            .iter()
            .take(2)
            .flat_map(|p| p.text(true).lines().map(String::from).collect::<Vec<_>>())
            .collect();
        let trusted = classify(&trusted_lines);
        // Keep the table guess for candidate discovery. Patient, date, sample and
        // report status come from words whose visibility is established.
        let candidates = Classification {
            doc_type: table_guess.doc_type,
            language: table_guess.language,
            scores: table_guess.scores,
            ..trusted.clone()
        };
        (candidates, Some(trusted), trusted_lines.join("\n"))
    } else {
        (table_guess, None, head_lines.join("\n"))
    };
    let (template, score) = match_template(&fingerprint_text, templates);
    if let Some(t) = template
        && cls.language.is_none()
    {
        cls.language = Some(t.locale.clone());
    }
    let mut ext = Extraction {
        pdf,
        cls,
        trusted_cls,
        template: template.cloned(),
        template_score: py_round3(score),
        pages: Vec::new(),
        pending_pages: Vec::new(),
        no_table_pages: Vec::new(),
    };
    let spanish_lab = ext.cls.doc_type == "lab_report" && ext.locale() == SPANISH_LOCALE;
    let mut recovered_spanish_lab = false;
    for page in &ext.pdf.pages {
        if !page.text_layer_ok {
            ext.pending_pages.push(page.page_no);
            continue;
        }
        let mut spec = ext.template.as_ref().map_or(&*GENERIC, |t| &t.spec);
        let mut result = extract_page(page, spec);
        if ext.template.is_some() && result.rows.is_empty() {
            spec = &GENERIC;
            result = extract_page(page, spec);
        }
        let lines: Vec<_> = page.table_text().lines().map(String::from).collect();
        let (page_cls, language) = classify_with_language_margin(&lines);
        let page_is_spanish_lab = page_cls.doc_type == "lab_report" && language == Some(SPANISH_LOCALE);
        let locale = (ext.template.is_none() && page_is_spanish_lab).then_some(SPANISH_LOCALE);
        let mut has_rows = !result.rows.is_empty();
        let mut needs_review = false;
        if (spanish_lab || page_is_spanish_lab)
            && matches!(ext.cls.doc_type.as_str(), "lab_report" | "other")
            && let Some(table) = infer_unlabelled_table(page, &GENERIC, result.first_header)
        {
            needs_review = table.needs_review || table.rows.iter().any(|r| r.kind == "pending");
            if !table.rows.is_empty() {
                has_rows = true;
                recovered_spanish_lab = true;
                ext.pages.push(PageRows {
                    page_no: page.page_no,
                    spec: GENERIC.clone(),
                    rows: table.rows,
                    locale,
                    language,
                });
            }
        }
        if !has_rows || needs_review {
            ext.no_table_pages.push(page.page_no);
        }
        ext.pages.push(PageRows {
            page_no: page.page_no,
            spec: spec.clone(),
            rows: result.rows,
            locale,
            language,
        });
    }
    if ext.pages.iter().any(|p| !p.rows.is_empty()) && ext.cls.doc_type == "other" {
        ext.cls.doc_type = "lab_report".into();
        if recovered_spanish_lab && ext.template.is_none() {
            ext.cls.language = Some(SPANISH_LOCALE.into());
        }
    }
    Ok(ext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ownhealth_core::pdfwrite::{Font, Writer};

    #[test]
    fn an_explicit_english_template_wins_on_a_spanish_page() -> Result<()> {
        let mut template = load_templates()?[0].clone();
        template.locale = "en".into();
        template.spec.locale = Some("en".into());
        let mut w = Writer::new();
        w.text(
            56.0,
            750.0,
            "LabNorte | Informe de laboratorio y análisis clínicos",
            Font::Regular,
            10.0,
        );
        w.text(
            56.0,
            732.0,
            "Fecha de toma: 18/06/2026. Muestra analizada con controles internos.",
            Font::Regular,
            10.0,
        );
        w.text(
            56.0,
            714.0,
            "Los valores se registran después de validar todas las determinaciones.",
            Font::Regular,
            10.0,
        );
        for (x, header) in [
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (430.0, "Valores de referencia"),
        ] {
            w.text(x, 666.0, header, Font::Regular, 10.0);
        }
        for (x, cell) in [
            (56.0, "Ferritina"),
            (245.0, "1,250"),
            (340.0, "ng/mL"),
            (430.0, "30 - 400"),
        ] {
            w.text(x, 648.0, cell, Font::Regular, 10.0);
        }
        let ext = extract_with_templates(read_pdf(&w.finish().pdf)?, &[template])?;
        assert!(ext.template.is_some());
        assert_eq!(ext.cls.language.as_deref(), Some("es"));
        let rows: Vec<_> = ext.rows_with_locale("result").collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, "en");
        Ok(())
    }
}
