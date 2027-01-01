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
pub const CODE_VERSION: &str = "b-18";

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
        let applied_locale = self.locale.unwrap_or(report_locale);
        // Preserve review on mixed reports even when a page supplies its own locale.
        let unclear_locale = self.language != Some(applied_locale) || applied_locale != report_locale;
        let value: String = row
            .text("value")
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '\'')
            .collect();
        let ambiguous = |printed: &str| grouped_number(printed, unclear_locale);
        let field = if ambiguous(&value) {
            "value"
        } else if ambiguous(row.text("ref_range")) {
            "range"
        } else {
            return None;
        };
        Some(Check {
            detail: Some(format!(
                "the printed separator needs review (page language: {}, applied locale: {applied_locale})",
                self.language.unwrap_or("unclear")
            )),
            ..Check::fail(field, "ambiguous_separator")
        })
    }
}

fn grouped_number(printed: &str, check_single_separator: bool) -> bool {
    printed
        .split(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .any(|token| {
            let Some((whole, tail)) = token.split_once(['.', ',']) else {
                return false;
            };
            (!whole.is_empty() && tail.contains(['.', ',']) && tail.split(['.', ',']).all(|part| !part.is_empty()))
                || (check_single_separator
                    && whole.bytes().any(|digit| digit != b'0')
                    && tail.len() == 3
                    && tail.bytes().all(|digit| digit.is_ascii_digit()))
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

    /// The language whose separators the rows of each page are read with, by page number.
    pub(crate) fn number_formats(&self) -> serde_json::Map<String, serde_json::Value> {
        let locale = |page: &PageRows| page.locale.unwrap_or_else(|| self.locale()).into();
        self.pages.iter().map(|p| (p.page_no.to_string(), locale(p))).collect()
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

/// `extract_model` with the caller's templates in place of the built-in ones: how a template is tried
/// before it is added to `VENDOR_FILES`.
pub fn extract_with_templates(pdf: PdfModel, templates: &[Template]) -> Result<Extraction> {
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
    let mut all_rows_on_spanish_tables = true;
    for page in &ext.pdf.pages {
        if !page.text_layer_ok {
            ext.pending_pages.push(page.page_no);
            continue;
        }
        let mut spec = ext.template.as_ref().map_or(&*GENERIC, |t| &t.spec);
        let mut result = extract_page(page, spec);
        let mut needs_review = result.needs_review;
        if ext.template.is_some() && result.rows.is_empty() {
            spec = &GENERIC;
            result = extract_page(page, spec);
            needs_review |= result.needs_review;
        }
        let lines: Vec<_> = page.table_text().lines().map(String::from).collect();
        let (page_cls, language) = classify_with_language_margin(&lines);
        // A language guess can help find review candidates. A locale override needs a clear winner.
        let page_is_spanish_lab =
            page_cls.doc_type == "lab_report" && page_cls.language.as_deref() == Some(SPANISH_LOCALE);
        let locale = (ext.template.is_none() && page_is_spanish_lab && language == Some(SPANISH_LOCALE))
            .then_some(SPANISH_LOCALE);
        let mut has_rows = !result.rows.is_empty();
        if (spanish_lab || page_is_spanish_lab)
            && matches!(ext.cls.doc_type.as_str(), "lab_report" | "other")
            && let Some(table) = infer_unlabelled_table(page, &GENERIC, result.first_header)
        {
            needs_review |= table.needs_review || table.rows.iter().any(|r| r.kind == "pending");
            recovered_spanish_lab |= needs_review || !table.rows.is_empty();
            if !table.rows.is_empty() {
                // A recovered Spanish layout can establish the report fallback
                // after cover pages even when its language score is close.
                all_rows_on_spanish_tables &= page_is_spanish_lab;
                has_rows = true;
                ext.pages.push(PageRows {
                    page_no: page.page_no,
                    spec: GENERIC.clone(),
                    rows: table.rows,
                    locale,
                    language,
                });
            }
        }
        // Only try headerless OCR after all language and template parsers.
        // A partially reconstructed page still needs a person to check it.
        if !has_rows
            && result.headers == 0
            && ext.template.is_none()
            && matches!(ext.cls.doc_type.as_str(), "lab_report" | "other")
        {
            result.rows = crate::tables::sparse_ocr_rows(page);
            has_rows = !result.rows.is_empty();
            needs_review |= has_rows;
        }
        if !has_rows || needs_review {
            ext.no_table_pages.push(page.page_no);
            recovered_spanish_lab |= page_is_spanish_lab;
        }
        all_rows_on_spanish_tables &= result.rows.is_empty() || locale == Some(SPANISH_LOCALE);
        ext.pages.push(PageRows {
            page_no: page.page_no,
            spec: spec.clone(),
            rows: result.rows,
            locale,
            language,
        });
    }
    let has_rows = ext.pages.iter().any(|p| !p.rows.is_empty());
    if (recovered_spanish_lab || has_rows) && ext.cls.doc_type == "other" {
        ext.cls.doc_type = "lab_report".into();
        // A Spanish table can establish the locale after cover pages. Keep an
        // established locale while any result or pending row still relies on it.
        if recovered_spanish_lab
            && ext.template.is_none()
            && (ext.cls.language.is_none() || (has_rows && all_rows_on_spanish_tables))
        {
            ext.cls.language = Some(SPANISH_LOCALE.into());
        }
    }
    Ok(ext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::parse_template;
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_core::demo::create_rivera_family;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::pdfwrite::{Font, Writer};
    use ownhealth_core::review::{CandidateIn, create_extraction_run, get_item, submit_candidate};
    use ownhealth_core::testing::TestDb;
    use ownhealth_normalize::{RowIn, normalize_pdf_row};

    #[tokio::test]
    async fn an_explicit_english_template_wins_on_a_spanish_page() -> anyhow::Result<()> {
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
        assert_separator_review(&ext).await
    }

    async fn assert_separator_review(ext: &Extraction) -> anyhow::Result<()> {
        assert!(ext.template.is_some());
        let (page, row, locale) = ext.rows_with_locale("result").next().expect("result row");
        let db = TestDb::new().await?;
        let mut conn = db.pool.acquire().await?;
        let family = create_rivera_family(&mut conn, "Rivera").await?;
        let profile = family.profile("alex");
        let doc = create_document(
            &mut conn,
            &NewDocument::upload(
                family.household_id,
                Some(profile),
                &"ab".repeat(32),
                "application/pdf",
                1,
            ),
        )
        .await?;
        let run = create_extraction_run(
            &mut conn,
            doc.id,
            ext.extractor(),
            ext.extractor_version(),
            &ext.config_hash(),
            None,
            None,
        )
        .await?;
        let normalized = normalize_pdf_row(
            &mut conn,
            &RowIn {
                profile_id: profile,
                printed_name: row.text("name"),
                printed_value: row.text("value"),
                printed_unit: Some(row.text("unit")),
                printed_range: Some(row.text("ref_range")),
                printed_flag: None,
                timing: ownhealth_core::observations::EffectiveTiming::unspecified(
                    "2026-06-18T00:00:00+00:00".parse()?,
                ),
                lang: locale,
                specimen: None,
                provider: ext.template.as_ref().map(|t| t.provider_name.as_str()),
                loinc: None,
                method: None,
                document_id: Some(doc.id),
            },
        )
        .await?;
        let mut checks = normalized.checks;
        checks.extend(page.separator_check(row, ext.locale()));
        let candidate = CandidateIn {
            page_no: row.page_no,
            bbox: row.bbox(),
            cells: row.cells.as_dict(),
            row_conf: row.conf(page.spec.prior),
            observation: normalized.observation,
            effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
            checks,
        };
        let outcome = submit_candidate(
            &mut conn,
            run,
            &candidate,
            "template_text",
            "matched",
            DEFAULT_THRESHOLD,
            false,
        )
        .await?;
        assert!(outcome.observation_id.is_none(), "{outcome:?}");
        let id = outcome.review_item_id.expect("an actual review item");
        let item = get_item(&mut conn, id).await?.expect("stored review item");
        assert_eq!(item.kind, "candidate_row");
        assert!(
            item.reasons.iter().any(|reason| reason == "ambiguous_separator"),
            "{:?}",
            item.reasons
        );
        Ok(())
    }

    fn mixed_template_page(locale: &str, collection_label: &str) -> Result<Extraction> {
        let template = parse_template(&format!(
            "id: locale-test\nversion: '1'\nprovider_name: LabNorte\nlocale: {locale}\n\
             fingerprint: {{all: [laboratorio]}}\n\
             columns: {{name: [analyte], value: [result], unit: [unit], ref_range: [ref. range]}}"
        ))?;
        let mut w = Writer::new();
        for (y, text) in [
            (750.0, "Laboratorio de la Costa"),
            (732.0, "Patient: Alex Rivera  Date of birth: 1979-05-14"),
            (714.0, &format!("{collection_label}: 2026-06-18")),
            (100.0, "Calle de la Paz y del Mar"),
            (82.0, "Consultas externas. Recepción central."),
        ] {
            w.text(56.0, y, text, Font::Regular, 10.0);
        }
        for (x, header, result) in [
            (56.0, "Analyte", "Ferritin"),
            (245.0, "Result", "1,250"),
            (340.0, "Unit", "ng/mL"),
            (430.0, "Ref. range", "30 - 400"),
        ] {
            w.text(x, 666.0, header, Font::Regular, 10.0);
            w.text(x, 648.0, result, Font::Regular, 10.0);
        }
        extract_with_templates(read_pdf(&w.finish().pdf)?, &[template])
    }

    #[tokio::test]
    async fn an_explicit_spanish_template_does_not_resolve_a_tie() -> anyhow::Result<()> {
        let ext = mixed_template_page("es", "Collected")?;
        assert_eq!(ext.rows_with_locale("result").next().expect("result row").2, "es");
        assert_separator_review(&ext).await
    }

    #[tokio::test]
    async fn an_explicit_spanish_template_does_not_resolve_a_one_word_margin() -> anyhow::Result<()> {
        let ext = mixed_template_page("es", "Drawn")?;
        assert_eq!(ext.rows_with_locale("result").next().expect("result row").2, "es");
        assert_separator_review(&ext).await
    }

    #[tokio::test]
    async fn an_explicit_english_template_does_not_resolve_a_tie() -> anyhow::Result<()> {
        let ext = mixed_template_page("en", "Collected")?;
        assert_eq!(ext.rows_with_locale("result").next().expect("result row").2, "en");
        assert_separator_review(&ext).await
    }

    #[test]
    fn grouped_separators_are_ambiguous_except_a_leading_zero_decimal() {
        for value in ["1,250", "1.250,0", "1,250,000", "1,250.00 - 2,500.00", "1.234.567,89"] {
            assert!(grouped_number(value, true), "{value}");
        }
        for value in ["0,125", "0.125", "0,125 - 0,250", "1,25", "1200.00"] {
            assert!(!grouped_number(value, true), "{value}");
        }
    }
}
