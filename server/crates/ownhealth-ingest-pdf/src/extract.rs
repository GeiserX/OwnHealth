//! PDF bytes -> classification and candidate rows, with no database (`ingest/pdf/extract.py`; the
//! eval uses this too).
//!
//! Order per page (ingestion.md 7): the vendor template when its fingerprint matched and the page has
//! its header, the generic table rules otherwise. A page without a usable text layer is `pending`:
//! no OCR, it waits for agent-assisted extraction or manual entry.

use ownhealth_core::Result;
use sha2::{Digest, Sha256};

use crate::classify::{Classification, SPANISH_LOCALE, classify};
use crate::py::py_round3;
use crate::tables::{GENERIC, Row, TableSpec, extract_page, infer_unlabelled_table};
use crate::templates::{Template, load_templates, match_template};
use crate::textlayer::{ENGINE, ENGINE_VERSION, PdfModel, read_pdf};

/// Bump when extraction code changes what it reads; part of the run's config hash.
pub const CODE_VERSION: &str = "b-7";

#[derive(Debug, Clone, PartialEq)]
pub struct PageRows {
    // A page can have both a rules-based and a template-based table.
    pub page_no: i32,
    pub spec: TableSpec,
    pub rows: Vec<Row>,
    /// A recovered Spanish table can follow pages classified in another language.
    pub locale: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub pdf: PdfModel,
    pub cls: Classification,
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
            .map(|(spec, row, _)| (spec, row))
            .collect()
    }

    pub fn pending(&self) -> Vec<&Row> {
        self.rows_with_locale("pending").map(|(_, row, _)| row).collect()
    }

    pub(crate) fn rows_with_locale(&self, kind: &'static str) -> impl Iterator<Item = (&TableSpec, &Row, &str)> {
        self.pages.iter().flat_map(move |p| {
            let lang = p.locale.unwrap_or_else(|| self.locale());
            p.rows
                .iter()
                .filter(move |r| r.kind == kind)
                .map(move |r| (&p.spec, r, lang))
        })
    }
}

pub fn extract(data: &[u8]) -> Result<Extraction> {
    extract_model(read_pdf(data)?)
}

/// `extract` on a page model already read: the text layer, or pages lane C read with OCR.
pub fn extract_model(pdf: PdfModel) -> Result<Extraction> {
    let head_lines: Vec<String> = pdf
        .pages
        .iter()
        .take(2)
        .flat_map(|p| p.text(true).lines().map(String::from).collect::<Vec<_>>())
        .collect();
    let mut cls = classify(&head_lines);
    let (template, score) = match_template(&head_lines.join("\n"), load_templates()?);
    if let Some(t) = template
        && cls.language.is_none()
    {
        cls.language = Some(t.locale.clone());
    }
    let mut ext = Extraction {
        pdf,
        cls,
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
        let page_is_spanish_lab = spanish_lab || {
            let lines: Vec<_> = page.text(true).lines().map(String::from).collect();
            let cls = classify(&lines);
            cls.doc_type == "lab_report" && cls.language.as_deref() == Some(SPANISH_LOCALE)
        };
        let mut has_rows = !result.rows.is_empty();
        let mut needs_review = false;
        if page_is_spanish_lab
            && matches!(ext.cls.doc_type.as_str(), "lab_report" | "other")
            && let Some(table) = infer_unlabelled_table(page, &GENERIC, result.first_header)
        {
            needs_review = table.needs_review;
            if !table.rows.is_empty() {
                has_rows = true;
                recovered_spanish_lab = true;
                ext.pages.push(PageRows {
                    page_no: page.page_no,
                    spec: GENERIC.clone(),
                    rows: table.rows,
                    locale: Some(SPANISH_LOCALE),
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
            locale: page_is_spanish_lab.then_some(SPANISH_LOCALE),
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
