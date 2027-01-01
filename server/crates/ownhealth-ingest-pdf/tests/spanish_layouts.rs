mod support;

use ownhealth_core::acceptance::{DEFAULT_THRESHOLD, MIN_THRESHOLD, auto_accept};
use ownhealth_core::observations::retract_observation;
use ownhealth_core::pdfwrite::{Font, Writer, text_width};
use ownhealth_core::review::{accept, create_extraction_run, finish_extraction_run, reject};
use ownhealth_ingest_pdf::extract::{CODE_VERSION, Extraction, extract};
use ownhealth_ingest_pdf::tables::{GENERIC, Row, extract_page, extract_unlabelled, find_headers};
use ownhealth_ingest_pdf::textlayer::{ENGINE, ENGINE_VERSION, PWord, PageModel};
use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::env::{env, items, obs, uuid};
use support::pdf::{Image, Pdf};

fn line(w: &mut Writer, y: f64, cells: &[(f64, &str)]) {
    for &(x, text) in cells {
        w.text(x, y, text, Font::Regular, 10.0);
    }
}

fn report(title: &str) -> Writer {
    let mut w = Writer::new();
    w.paragraph(title, Font::Bold, 14.0, 18.0);
    w.paragraph("Centro de análisis clínicos Río Claro", Font::Regular, 10.0, 14.0);
    w.paragraph(
        "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979",
        Font::Regular,
        10.0,
        14.0,
    );
    w.paragraph(
        "Fecha de toma: 18/06/2026    Muestra: RC-SYN-87",
        Font::Regular,
        10.0,
        14.0,
    );
    w
}

fn checked(w: Writer) -> anyhow::Result<Extraction> {
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert!(ext.pending_pages.is_empty() && ext.no_table_pages.is_empty());
    Ok(ext)
}

fn cells(ext: &Extraction) -> Vec<[&str; 4]> {
    ext.results()
        .into_iter()
        .map(|(_, r)| [r.text("name"), r.text("value"), r.text("unit"), r.text("ref_range")])
        .collect()
}

#[test]
fn unlabelled_table_excludes_patient_columns_and_dated_footer() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos");
    line(
        &mut w,
        657.0,
        &[(56.0, "Paciente: Alex Rivera"), (245.0, "F. nacimiento: 14/05/1979")],
    );
    line(
        &mut w,
        643.0,
        &[
            (56.0, "Código"),
            (245.0, "Referencia interna"),
            (325.0, "Muestra: RC-SYN-87"),
        ],
    );
    line(
        &mut w,
        628.0,
        &[(56.0, "Glucosa"), (245.0, "86"), (325.0, "mg/dL"), (456.0, "70 - 100")],
    );
    line(
        &mut w,
        610.0,
        &[
            (56.0, "Creatinina"),
            (245.0, "0,9"),
            (325.0, "mg/dL"),
            (456.0, "0,5 - 1,2"),
        ],
    );
    line(&mut w, 592.0, &[(456.0, "Archivo del centro")]);
    line(&mut w, 574.0, &[(56.0, "Impresión"), (245.0, "2026-06-21")]);
    line(&mut w, 460.0, &[(56.0, "Fecha de entrega"), (245.0, "21/06/2026")]);
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "mg/dL", "70 - 100"],
            ["Creatinina", "0,9", "mg/dL", "0,5 - 1,2"],
        ]
    );
    Ok(())
}

#[test]
fn unlabelled_table_keeps_numeric_rows_with_units_at_its_edges() {
    // The first and last results have an 8-point gap before the value. The two
    // middle rows have enough space to establish the column alignment.
    let words = [
        (100.0, "Edad", 96.0, "47", "a", ""),
        (112.0, "Glucosa", 96.0, "86", "mg/dL", ""),
        (130.0, "Sodio", 82.0, "142", "mmol/L", "135 - 145"),
        (148.0, "TSH", 80.0, "2,4", "mUI/L", "0,3 - 4,2"),
        (234.0, "Creatinina", 96.0, "0,9", "mg/dL", "Adultos: 0,5 - 1,2"),
    ]
    .into_iter()
    .flat_map(|(top, name, name_right, value, unit, range)| {
        [
            (name, 56.0, name_right),
            (value, 104.0, 120.0),
            (unit, 200.0, 240.0),
            (range, 350.0, 410.0),
        ]
        .into_iter()
        .filter(|(text, _, _)| !text.is_empty())
        .map(move |(text, x0, x1)| PWord::new(text, x0, top, x1, top + 10.0))
    })
    .collect();
    let page = PageModel {
        page_no: 1,
        width: 594.0,
        height: 840.0,
        text_layer_ok: true,
        words,
        flags: Default::default(),
    };
    let rows = extract_unlabelled(&page, &GENERIC, None).expect("aligned results");
    let names: Vec<_> = rows.iter().map(|row| row.text("name")).collect();
    assert_eq!(names, ["Glucosa", "Sodio", "TSH", "Creatinina"]);
    assert!(rows.iter().all(|row| row.conf(GENERIC.prior) < MIN_THRESHOLD));
}

#[test]
fn wide_prose_after_a_table_gap_is_not_a_result() -> anyhow::Result<()> {
    for (title, header, footer, template) in [
        (
            "Informe de laboratorio Río Claro",
            ["Prueba", "Resultado", "Unidades", "Valores de referencia"],
            [
                (56.0, "Hospital Río Claro"),
                (245.0, "C/ Mayor 12"),
                (433.0, "Tel: 912345678"),
            ],
            None,
        ),
        (
            "Laboratory results",
            ["Test", "Result", "Units", "Reference range"],
            [
                (56.0, "Laboratory director: Dr. Example"),
                (245.0, "Accredited clinical"),
                (433.0, "laboratory 0000"),
            ],
            None,
        ),
        (
            "LabNorte. Informe de laboratorio",
            ["Prueba", "Resultado", "Unidades", "Valores de referencia"],
            [
                (56.0, "Hospital Río Claro"),
                (245.0, "C/ Mayor 12"),
                (340.0, "Tel: 912345678"),
            ],
            Some("es/labnorte"),
        ),
    ] {
        let mut w = Writer::new();
        line(&mut w, 750.0, &[(56.0, title)]);
        let columns = [56.0, 245.0, 340.0, 433.0];
        line(
            &mut w,
            647.0,
            &std::array::from_fn::<_, 4, _>(|i| (columns[i], header[i])),
        );
        line(
            &mut w,
            629.0,
            &[(56.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (433.0, "70 - 100")],
        );
        line(
            &mut w,
            611.0,
            &[(56.0, "Sodio"), (245.0, "142"), (340.0, "mmol/L"), (433.0, "135 - 145")],
        );
        line(
            &mut w,
            470.0,
            &[
                (56.0, "Potasio"),
                (245.0, "4,1"),
                (340.0, "mmol/L"),
                (433.0, "3,5 - 5,1"),
            ],
        );
        line(&mut w, 450.0, &footer);
        let ext = checked(w)?;
        assert_eq!(ext.template.as_ref().map(|t| t.id.as_str()), template);
        assert_eq!(
            cells(&ext).iter().map(|r| r[0]).collect::<Vec<_>>(),
            ["Glucosa", "Sodio", "Potasio"],
            "{title}"
        );
    }
    Ok(())
}

#[test]
fn dated_and_certification_footers_are_excluded_without_a_gap() -> anyhow::Result<()> {
    let mut w = report("Informe de laboratorio Río Claro");
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (433.0, "Valores de referencia"),
        ],
    );
    line(
        &mut w,
        630.0,
        &[(56.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (433.0, "70 - 100")],
    );
    line(&mut w, 612.0, &[(56.0, "Entrega de resultados"), (245.0, "21/06/2026")]);
    line(
        &mut w,
        594.0,
        &[(56.0, "Gestión de calidad"), (245.0, "Certificado ISO 9001")],
    );
    line(&mut w, 576.0, &[(56.0, "Contacto"), (245.0, "www.example.test")]);
    let ext = checked(w)?;
    assert_eq!(cells(&ext), [["Glucosa", "86", "mg/dL", "70 - 100"]]);
    Ok(())
}

fn mixed_template_report() -> Writer {
    let mut w = report("LabNorte. Informe de análisis clínicos");
    line(
        &mut w,
        666.0,
        &[(56.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (433.0, "70 - 100")],
    );
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Creatinina"),
            (245.0, "< 0,9"),
            (340.0, "mg/dL"),
            (433.0, "< 1,2"),
        ],
    );
    line(
        &mut w,
        620.0,
        &[
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (433.0, "Valores de referencia"),
        ],
    );
    line(
        &mut w,
        602.0,
        &[(56.0, "Sodio"), (245.0, "142"), (340.0, "mmol/L"), (433.0, "135 - 145")],
    );
    w
}

fn assert_inferred(ext: &Extraction) {
    assert!(!ext.results().is_empty());
    for (spec, row) in ext.results() {
        assert!(row.conf(1.0) < MIN_THRESHOLD, "{}", row.text("name"));
        for threshold in [DEFAULT_THRESHOLD, MIN_THRESHOLD] {
            assert!(!auto_accept(row.conf(spec.prior), &[], "rules_text", "matched", threshold).auto);
        }
    }
}

#[tokio::test]
async fn inferred_rows_in_a_matched_template_stay_in_review() -> anyhow::Result<()> {
    let ext = checked(mixed_template_report())?;
    assert_eq!(ext.template.as_ref().map(|t| t.id.as_str()), Some("es/labnorte"));
    let rows = ext.results();
    assert_eq!(rows.len(), 3);
    let rules = "rules:generic-table";
    let template = "template:es/labnorte";
    let sources: Vec<_> = rows
        .iter()
        .map(|(s, r)| (r.text("name"), s.extractor.as_str()))
        .collect();
    assert_eq!(
        sources,
        [("Glucosa", rules), ("Creatinina", rules), ("Sodio", template)]
    );
    for (spec, row) in &rows[..2] {
        assert!(row.conf(spec.prior) < MIN_THRESHOLD);
        assert!(spec.prior < 1.0);
    }
    for threshold in [MIN_THRESHOLD, DEFAULT_THRESHOLD] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let doc = e
            .store_pdf(&mut c, &mixed_template_report().finish().pdf, "mixed.pdf")
            .await?;
        let summary = import_pdf_opts(&mut c, &e.blobs, doc, false, ImportOptions { threshold, ocr: false }).await?;
        let identity: String = sqlx::query_scalar("select identity_match from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(identity, "matched");
        assert_eq!(summary.accepted, 1);
        let queued = items(&mut c, doc, Some("candidate_row")).await?;
        assert_eq!(queued.len(), 2);
        assert_eq!(obs(&mut c, doc).await?[0]["printed_name"], "Sodio");
        for item in queued {
            let payload = &item["payload"];
            assert_eq!(payload["allowance"], "rules_text");
            assert!(
                payload["row_conf"]
                    .as_f64()
                    .is_some_and(|confidence| confidence < MIN_THRESHOLD)
            );
            assert!(
                payload["checks"]
                    .as_array()
                    .expect("review checks")
                    .iter()
                    .all(|check| check["ok"] == true)
            );
            accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
        }
        let rows = obs(&mut c, doc).await?;
        let comparator = rows
            .iter()
            .find(|row| row["printed_name"] == "Creatinina")
            .expect("comparator row");
        assert_eq!(comparator["value_cmp"], "<");
        assert_eq!(comparator["interpretation"], "N");
    }
    Ok(())
}

#[test]
fn lowercase_connectors_are_not_flag_headers() -> anyhow::Result<()> {
    for prose in ["Test a result", "Analyse à résultat", "Prueba a resultado"] {
        let words: Vec<_> = prose
            .split_whitespace()
            .zip([56.0, 95.0, 105.0])
            .map(|(word, x)| PWord::new(word, x, 100.0, x + 8.0, 110.0))
            .collect();
        assert!(find_headers(&[words], &GENERIC).is_empty(), "{prose}");
    }
    let mut w = report("Informe de laboratorio");
    line(
        &mut w,
        650.0,
        &[
            (56.0, "Prueba"),
            (210.0, "A"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
        ],
    );
    line(
        &mut w,
        632.0,
        &[(56.0, "Glucosa"), (210.0, "A"), (245.0, "86"), (340.0, "mg/dL")],
    );
    let ext = checked(w)?;
    let rows = ext.results();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.text("flag"), "A");
    assert_eq!(rows[0].1.text("name"), "Glucosa");
    Ok(())
}

#[test]
fn tight_percent_unit_does_not_split_a_detached_comparator() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos");
    line(
        &mut w,
        628.0,
        &[(56.0, "HbA1c"), (245.0, "5,4"), (264.0, "%"), (456.0, "4,0 - 5,6")],
    );
    line(
        &mut w,
        610.0,
        &[
            (56.0, "Creatinina"),
            (211.0, "A"),
            (235.0, "<"),
            (260.0, "0,9"),
            (325.0, "mg/dL"),
            (456.0, "0,5 - 1,2"),
        ],
    );
    line(&mut w, 601.0, &[(456.0, "Adultos")]);
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["HbA1c", "5,4", "%", "4,0 - 5,6"],
            ["Creatinina", "< 0,9", "mg/dL", "0,5 - 1,2 Adultos"],
        ]
    );
    assert_eq!(ext.results()[1].1.text("flag"), "A");
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn validation_only_header_and_single_row_lab_title_are_inferred() -> anyhow::Result<()> {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    line(&mut w, 661.0, &[(530.0, "Validación")]);
    for (y, name, value) in [
        (643.0, "Anticuerpo de cribado", "Positivo"),
        (625.0, "Anticuerpo adicional", "Negativo"),
        (470.0, "Anticuerpo de control", "Negativo"),
    ] {
        line(&mut w, y, &[(56.0, name), (245.0, value), (530.0, "Disponible")]);
    }
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpo de cribado", "Positivo", "", ""],
            ["Anticuerpo adicional", "Negativo", "", ""],
            ["Anticuerpo de control", "Negativo", "", ""],
        ]
    );
    assert_inferred(&ext);

    for (title, expect_result) in [("Hematología y análisis clínicos", true), ("Análisis clínicos", false)] {
        let mut w = report(title);
        line(
            &mut w,
            628.0,
            &[(56.0, "Plaquetas"), (245.0, "245"), (325.0, "x10^9/L")],
        );
        let ext = extract(&w.finish().pdf)?;
        if expect_result {
            assert_eq!(cells(&ext), [["Plaquetas", "245", "x10^9/L", ""]]);
            assert_inferred(&ext);
        } else {
            assert!(ext.results().is_empty());
        }
    }
    Ok(())
}

#[test]
fn public_hospital_aligned_rows_without_column_labels() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos");
    line(&mut w, 650.0, &[(56.0, "BIOQUÍMICA DE SANGRE")]);
    line(
        &mut w,
        628.0,
        &[(56.0, "Glucosa"), (245.0, "86"), (325.0, "mg/dL"), (456.0, "70 - 100")],
    );
    line(
        &mut w,
        610.0,
        &[
            (56.0, "Creatinina"),
            (235.0, "< 0,9"),
            (325.0, "mg/dL"),
            (456.0, "0,5 - 1,2"),
        ],
    );
    line(
        &mut w,
        592.0,
        &[
            (56.0, "Proteína total"),
            (245.0, "6,8"),
            (325.0, "g/dL"),
            (456.0, "> 5,5"),
        ],
    );
    line(
        &mut w,
        574.0,
        &[
            (56.0, "Albúmina"),
            (245.0, "ilegible"),
            (325.0, "g/dL"),
            (456.0, "3,3 - 5,2"),
        ],
    );
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "mg/dL", "70 - 100"],
            ["Creatinina", "< 0,9", "mg/dL", "0,5 - 1,2"],
            ["Proteína total", "6,8", "g/dL", "> 5,5"],
            ["Albúmina", "ilegible", "g/dL", "3,3 - 5,2"],
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

fn immunology_report() -> Writer {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    line(&mut w, 665.0, &[(56.0, "AUTOINMUNIDAD")]);
    line(
        &mut w,
        647.0,
        &[(280.0, "Resultado"), (389.0, "Unidad"), (455.0, "Rango de referencia")],
    );
    line(
        &mut w,
        629.0,
        &[
            (60.0, "Anticuerpos antinucleares"),
            (284.0, "Positivo 1/320"),
            (455.0, "Negativo"),
        ],
    );
    line(
        &mut w,
        611.0,
        &[
            (60.0, "Anticuerpos de control"),
            (284.0, "Negativo"),
            (455.0, "Negativo"),
        ],
    );
    line(
        &mut w,
        593.0,
        &[
            (60.0, "Anticuerpo soluble"),
            (284.0, "< 7"),
            (389.0, "U/mL"),
            (455.0, "< 9"),
        ],
    );
    line(
        &mut w,
        575.0,
        &[
            (60.0, "Anticuerpo adicional"),
            (284.0, "> 14"),
            (389.0, "U/mL"),
            (455.0, "> 12"),
        ],
    );
    line(
        &mut w,
        557.0,
        &[(60.0, "Anticuerpo de patrón"), (284.0, "1/640"), (455.0, "<1/80")],
    );
    line(
        &mut w,
        539.0,
        &[
            (60.0, "Anticuerpo complementario"),
            (284.0, ">= 12"),
            (389.0, "U/mL"),
            (455.0, "12 - 20"),
        ],
    );
    line(
        &mut w,
        521.0,
        &[
            (60.0, "Anticuerpo auxiliar"),
            (284.0, "<= 6"),
            (389.0, "U/mL"),
            (455.0, "3 - 9"),
        ],
    );
    line(
        &mut w,
        503.0,
        &[(60.0, "Patrón de fluorescencia"), (284.0, "Negativo (RS-7)")],
    );
    line(
        &mut w,
        485.0,
        &[(
            60.0,
            "Método de lectura con una nota explicativa sin otro resultado para este patrón",
        )],
    );
    line(&mut w, 443.0, &[(166.0, "Firmado el 21 de junio de 2026")]);
    w
}

#[test]
fn immunology_without_a_name_column_label() -> anyhow::Result<()> {
    let ext = checked(immunology_report())?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpos antinucleares", "Positivo 1/320", "", "Negativo"],
            ["Anticuerpos de control", "Negativo", "", "Negativo"],
            ["Anticuerpo soluble", "< 7", "U/mL", "< 9"],
            ["Anticuerpo adicional", "> 14", "U/mL", "> 12"],
            ["Anticuerpo de patrón", "1/640", "", "<1/80"],
            ["Anticuerpo complementario", ">= 12", "U/mL", "12 - 20"],
            ["Anticuerpo auxiliar", "<= 6", "U/mL", "3 - 9"],
            ["Patrón de fluorescencia", "Negativo (RS-7)", "", ""],
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

#[tokio::test]
async fn hospital_panel_with_normality_header() -> anyhow::Result<()> {
    let mut pdf = Pdf::new();
    pdf.transformed(0.0, 0.0, 0.8, |p| {
        p.rect_fill(0.0, 0.0, 750.0, 1050.0, (0.0, 0.0, 0.0));
    });
    pdf.image_page(Image {
        width: 1,
        height: 1,
        rgb: vec![255, 255, 255],
    });
    let font = "Helvetica";
    pdf.draw_string(font, 12.0, 56.0, 790.0, "Informe de laboratorio Río Claro", None);
    pdf.draw_string(
        font,
        10.0,
        56.0,
        767.0,
        "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979",
        None,
    );
    pdf.draw_string(
        font,
        10.0,
        56.0,
        750.0,
        "Análisis clínicos - determinaciones de bioquímica",
        None,
    );
    pdf.draw_string(font, 10.0, 56.0, 731.0, "Fecha de toma: 18/06/2026", None);
    pdf.transformed(45.0, 638.0, 0.8, |p| {
        p.rect_fill(0.0, 0.0, 632.0, 26.0, (0.3, 0.3, 0.3))
    });
    for (x, text) in [
        (56.0, "Prueba"),
        (244.0, "Resultado"),
        (340.0, "Unidades"),
        (433.0, "Valores de normalidad"),
    ] {
        pdf.draw_string(font, 10.0, x, 647.0, text, Some((1.0, 1.0, 1.0)));
    }
    for (y, values) in [
        (629.0, ["Glucosa", "88", "mg/dL", "68 - 105"]),
        (611.0, ["Cribado", "Negativo", "", "Negativo"]),
    ] {
        for (x, text) in [56.0, 244.0, 340.0, 433.0].into_iter().zip(values) {
            pdf.draw_string(font, 10.0, x, y, text, None);
        }
    }
    pdf.draw_string(font, 10.0, 240.0, 595.0, "999", Some((1.0, 1.0, 1.0)));
    pdf.show_page();
    for (y, text) in [
        (790.0, "Informe de laboratorio. Resultados de la segunda página."),
        (765.0, "Los valores de referencia proceden de los controles internos."),
        (
            741.0,
            "Las determinaciones se calibraron antes del análisis de la muestra.",
        ),
    ] {
        pdf.draw_string(font, 10.0, 56.0, y, text, None);
    }
    for (x, header) in [
        (56.0, "Prueba"),
        (244.0, "Resultado"),
        (340.0, "Unidades"),
        (433.0, "Valores de referencia"),
    ] {
        pdf.draw_string(font, 10.0, x, 647.0, header, None);
    }
    for (x, text) in [56.0, 244.0, 340.0, 433.0]
        .into_iter()
        .zip(["Creatinina", "0,9", "mg/dL", "0,5 - 1,2"])
    {
        pdf.draw_string(font, 10.0, x, 629.0, text, None);
    }
    pdf.show_page();
    let pdf = pdf.finish();
    let ext = extract(&pdf)?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert!(
        ext.pending_pages.is_empty() && ext.no_table_pages.is_empty(),
        "pending pages {:?}, unread tables {:?}",
        ext.pending_pages,
        ext.no_table_pages
    );
    assert!(
        ext.pdf.pages[0]
            .words
            .iter()
            .any(|w| w.text == "999" && w.hidden.is_some())
    );
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "88", "mg/dL", "68 - 105"],
            ["Cribado", "Negativo", "", "Negativo"],
            ["Creatinina", "0,9", "mg/dL", "0,5 - 1,2"],
        ]
    );
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "raster-visibility.pdf").await?;
    let fallback = ownhealth_ingest_pdf::pages::page_words(&mut c, &e.blobs, doc, 2).await?;
    assert!(fallback.iter().any(|word| word.text == "Creatinina"));
    assert!(fallback.iter().all(|word| word.text != "Glucosa"));
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    let state: (String, bool) =
        sqlx::query_as("select identity_match, collected_at is null from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    let extraction = items(&mut c, doc, Some("candidate_row")).await?;
    let words_stored: bool =
        sqlx::query_scalar("select words_blob is not null from document_page where document_id = $1 and page_no = 1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert!(words_stored, "import must store the page 1 word layer");
    let untrusted_word = ownhealth_ingest_pdf::pages::page_words(&mut c, &e.blobs, doc, 1)
        .await?
        .into_iter()
        .find(|word| word.text == "88")
        .expect("the stored layer records the recovered word");
    let ground = ownhealth_ingest_pdf::pages::ground_value(&mut c, &e.blobs, doc, 1, "Glucosa", "88").await?;
    assert_eq!(
        (
            summary.accepted,
            summary.reasons.get("not_grounded"),
            obs(&mut c, doc).await?.len()
        ),
        (0, Some(&3), 0)
    );
    assert_eq!(state, ("missing".into(), true));
    assert_eq!(extraction.len(), 3);
    assert_eq!(untrusted_word.hidden.as_deref(), Some("uncertain_text_visibility"));
    assert_eq!(ground, None);
    Ok(())
}

#[test]
fn private_lab_with_value_and_reference_headers_only() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    line(
        &mut w,
        647.0,
        &[(225.0, "Valor hallado"), (436.0, "Valor de referencia")],
    );
    line(
        &mut w,
        629.0,
        &[(56.0, "Potasio"), (240.0, "4,1 mmol/L"), (436.0, "3,4 a 5,1")],
    );
    line(
        &mut w,
        611.0,
        &[(56.0, "Sodio"), (240.0, "138 mmol/L"), (436.0, "135 a 145")],
    );
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Potasio", "4,1", "mmol/L", "3,4 a 5,1"],
            ["Sodio", "138", "mmol/L", "135 a 145"]
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn serology_with_an_unlabelled_result_column() -> anyhow::Result<()> {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    line(&mut w, 661.0, &[(530.0, "Validación")]);
    line(
        &mut w,
        645.0,
        &[(56.0, "Serología"), (346.0, "Unidades"), (420.0, "Val. referencia")],
    );
    line(
        &mut w,
        627.0,
        &[
            (60.0, "Anticuerpo de cribado"),
            (245.0, "Positivo"),
            (420.0, "Negativo"),
            (530.0, "Disponible"),
        ],
    );
    line(
        &mut w,
        609.0,
        &[
            (60.0, "Anticuerpo adicional"),
            (245.0, "< 5"),
            (346.0, "U/mL"),
            (420.0, "< 8"),
            (530.0, "Disponible"),
        ],
    );
    line(&mut w, 618.0, &[(56.0, "Página 1 de 2")]);
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpo de cribado", "Positivo", "", "Negativo"],
            ["Anticuerpo adicional", "< 5", "U/mL", "< 8"]
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn readable_result_table_with_an_isolated_unmapped_symbol() -> anyhow::Result<()> {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    line(
        &mut w,
        647.0,
        &[
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (433.0, "Valores de referencia"),
        ],
    );
    line(
        &mut w,
        629.0,
        &[(56.0, "Glucosa"), (245.0, "88"), (340.0, "mg/dL"), (433.0, "< 105")],
    );
    line(
        &mut w,
        611.0,
        &[(56.0, "Anticuerpo"), (245.0, "(cid:41)"), (433.0, "Negativo")],
    );
    line(
        &mut w,
        593.0,
        &[
            (56.0, "Creatinina"),
            (245.0, "0,9"),
            (340.0, "mg/dL"),
            (433.0, "< 1,2 (cid:41)"),
        ],
    );
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "88", "mg/dL", "< 105"],
            ["Anticuerpo", "(cid:41)", "", "Negativo"],
            ["Creatinina", "0,9", "mg/dL", "< 1,2 (cid:41)"],
        ]
    );
    for (spec, row) in &ext.results()[1..] {
        assert!(row.conf(spec.prior) <= 0.5);
    }
    Ok(())
}

#[tokio::test]
async fn confirming_pdf_rows_preserves_comparators_text_and_ranges() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e
        .store_pdf(&mut c, &immunology_report().finish().pdf, "immunology.pdf")
        .await?;
    import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert!(items(&mut c, doc, Some("pending_document")).await?.is_empty());
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(queued.len(), 8);
    for item in queued {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }
    let rows = obs(&mut c, doc).await?;
    let find = |name: &str| rows.iter().find(|r| r["printed_name"] == name).expect("confirmed row");
    let titre = find("Anticuerpos antinucleares");
    assert_eq!(titre["value_text"], "Positivo 1/320");
    assert_eq!(titre["printed_ref_range"], "Negativo");
    assert_eq!(find("Anticuerpos de control")["value_text"], "Negativo");
    assert_eq!(find("Patrón de fluorescencia")["value_text"], "Negativo (RS-7)");
    assert_eq!(find("Anticuerpo de patrón")["value_text"], "1/640");
    assert_eq!(find("Anticuerpo de patrón")["printed_ref_range"], "<1/80");
    let bounds: Vec<(String, Option<Decimal>, Option<Decimal>)> =
        sqlx::query_as("select value_cmp, ref_low, ref_high from observation where document_id = $1 and value_num is not null order by printed_name")
            .bind(doc).fetch_all(&mut *c).await?;
    let d = |n| Some(Decimal::from(n));
    assert_eq!(
        bounds,
        [
            (">".into(), d(12), None),
            ("<=".into(), d(3), d(9)),
            (">=".into(), d(12), d(20)),
            ("<".into(), None, d(9)),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn pdf_comparators_and_spanish_decimal_separators_reach_normalization() -> anyhow::Result<()> {
    let mut pdf = Pdf::new();
    let mut line = |y, cells: &[(f64, &str)]| {
        for &(x, text) in cells {
            pdf.draw_string("Vera", 10.0, x, y, text, None);
        }
    };
    line(752.0, &[(56.0, "Informe de análisis clínicos")]);
    line(
        734.0,
        &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
    );
    line(716.0, &[(56.0, "Fecha de toma: 18/06/2026")]);
    line(
        647.0,
        &[
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (433.0, "Valores de referencia"),
        ],
    );
    let cases = [
        ("Creatinina", "≤ 0,9", "mg/dL", "≤ 1,2", Some("<="), "0.9", "N"),
        ("Sodio", "≥ 142", "mmol/L", "≥ 135", Some(">="), "142", "N"),
        ("Potasio", "=< 4,1", "mmol/L", "< 5,1", Some("<="), "4.1", "N"),
        ("Glucosa", "=> 86", "mg/dL", "> 70", Some(">="), "86", "N"),
        ("Fósforo", "1.234", "mg/dL", "< 5", None, "1.234", "N"),
        ("Bilirrubina total", "1,2", "mg/dL", "< 1,3", None, "1.2", "N"),
    ];
    for (y, &(name, value, unit, range, ..)) in (0..).map(|i| 629.0 - f64::from(i) * 18.0).zip(&cases) {
        line(y, &[(56.0, name), (245.0, value), (340.0, unit), (433.0, range)]);
    }
    let pdf = pdf.finish();
    let ext = extract(&pdf)?;
    assert_inferred(&ext);
    let printed: Vec<_> = ext
        .results()
        .into_iter()
        .map(|(_, row)| (row.text("name"), row.text("value")))
        .collect();
    let expected: Vec<_> = cases.iter().map(|&(name, value, ..)| (name, value)).collect();
    assert_eq!(printed, expected);
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "comparators.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: MIN_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.accepted, 0);
    assert_eq!(summary.reasons.get("ambiguous_separator"), Some(&1));
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(queued.len(), cases.len());
    for item in queued {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }
    let rows = obs(&mut c, doc).await?;
    for (name, value, _, _, comparator, number, interpretation) in cases {
        let row = rows.iter().find(|row| row["printed_name"] == name).unwrap_or_else(|| {
            panic!(
                "missing {name}: {:?}",
                rows.iter().map(|r| &r["printed_name"]).collect::<Vec<_>>()
            )
        });
        assert_eq!(row["printed_value"], value);
        assert_eq!(row["value_cmp"].as_str(), comparator);
        assert_eq!(row["value_num"].to_string(), number);
        assert_eq!(row["interpretation"], interpretation);
    }
    Ok(())
}

fn result_header(w: &mut Writer, y: f64) {
    line(
        w,
        y,
        &[
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (415.0, "Referencia"),
            (545.0, "Validación"),
        ],
    );
}

#[test]
fn recognized_metadata_is_never_a_result_row() -> anyhow::Result<()> {
    for labelled in [false, true] {
        let mut w = report("Informe de resultados de pruebas de laboratorio");
        if labelled {
            result_header(&mut w, 665.0);
        }
        line(
            &mut w,
            647.0,
            &[(56.0, "Glucosa"), (245.0, "95"), (340.0, "mg/dL"), (415.0, "70 - 110")],
        );
        for (i, (label, value)) in [
            ("NHC:", "00482910"),
            ("DNI:", "12345678A"),
            ("Nombre del titular:", "Carmen Ortega"),
            ("Edad:", "42"),
            ("Médico solicitante:", "Carmen Ortega"),
        ]
        .into_iter()
        .enumerate()
        {
            line(&mut w, 629.0 - 18.0 * i as f64, &[(56.0, label), (245.0, value)]);
        }
        line(
            &mut w,
            539.0,
            &[(56.0, "Sodio"), (245.0, "141"), (340.0, "mmol/L"), (415.0, "135 - 145")],
        );
        let ext = extract(&w.finish().pdf)?;
        assert_eq!(ext.cls.doc_type, "lab_report");
        assert!(ext.pending_pages.is_empty());
        assert_eq!(
            cells(&ext),
            [
                ["Glucosa", "95", "mg/dL", "70 - 110"],
                ["Sodio", "141", "mmol/L", "135 - 145"]
            ],
            "labelled: {labelled}"
        );
        // Inferred rows bracket the skipped lines, so the page itself needs review.
        assert_eq!(ext.no_table_pages, if labelled { vec![] } else { vec![1] });
    }
    Ok(())
}

#[test]
fn validation_annotation_is_kept_out_of_the_metadata_check() -> anyhow::Result<()> {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    result_header(&mut w, 647.0);
    for (y, name, annotation) in [
        (629.0, "Glucosa", "18/06/2026"),
        (611.0, "Glucosa de control", "Firma digital"),
    ] {
        line(
            &mut w,
            y,
            &[
                (56.0, name),
                (245.0, "95"),
                (340.0, "mg/dL"),
                (415.0, "70 - 110"),
                (545.0, annotation),
            ],
        );
    }
    line(&mut w, 593.0, &[(545.0, "Firma digital")]);
    assert_eq!(
        cells(&checked(w)?),
        [
            ["Glucosa", "95", "mg/dL", "70 - 110"],
            ["Glucosa de control", "95", "mg/dL", "70 - 110"]
        ]
    );
    Ok(())
}

#[test]
fn unmapped_glyph_in_a_continuation_caps_the_completed_row() -> anyhow::Result<()> {
    let mut w = report("Informe de resultados de pruebas de laboratorio");
    result_header(&mut w, 647.0);
    line(
        &mut w,
        629.0,
        &[(56.0, "Glucosa"), (245.0, "95"), (340.0, "mg/dL"), (415.0, "70 - 110")],
    );
    line(&mut w, 617.0, &[(415.0, "Mujeres: (cid:41) 65 - 105")]);
    line(
        &mut w,
        593.0,
        &[(56.0, "Glucosa"), (245.0, "92"), (340.0, "mg/dL"), (415.0, "70 - 110")],
    );
    line(&mut w, 581.0, &[(56.0, "en plasma (cid:42)")]);
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "95", "mg/dL", "70 - 110 Mujeres: (cid:41) 65 - 105"],
            ["Glucosa en plasma (cid:42)", "92", "mg/dL", "70 - 110"],
        ]
    );
    for (spec, row) in ext.results() {
        assert!(row.conf(spec.prior) <= 0.5, "{:?}", row.cells);
    }
    Ok(())
}

#[test]
fn oversized_numeric_line_does_not_stall_unlabelled_extraction() {
    use std::{sync::mpsc, thread, time::Duration};

    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut words = Vec::new();
        for (top, name, value, range) in [
            (100.0, "Glucosa", "95", "70 - 110"),
            (130.0, "Creatinina", "0,9", "0,5 - 1,2"),
        ] {
            words.extend([
                PWord::new(name, 56.0, top, 105.0, top + 10.0),
                PWord::new(value, 245.0, top, 260.0, top + 10.0),
                PWord::new("mg/dL", 340.0, top, 370.0, top + 10.0),
                PWord::new(range, 415.0, top, 465.0, top + 10.0),
            ]);
        }
        words.extend((0..1500).map(|i| {
            let x = 56.0 + f64::from(i) * 20.0;
            PWord::new("95", x, 115.0, x + 6.0, 125.0)
        }));
        let page = PageModel {
            page_no: 1,
            width: 31_000.0,
            height: 840.0,
            words,
            text_layer_ok: true,
            flags: Default::default(),
        };
        send.send(extract_unlabelled(&page, &GENERIC, None))
            .expect("test receiver");
    });
    let rows = receive
        .recv_timeout(Duration::from_secs(3))
        .expect("extraction should finish within 3 seconds")
        .expect("valid rows surrounding the oversized line");
    assert_eq!(
        rows.iter().map(|r| r.text("name")).collect::<Vec<_>>(),
        ["Glucosa", "Creatinina"]
    );
}

#[tokio::test]
async fn inferred_duplicate_at_a_subminimum_threshold_requires_review() -> anyhow::Result<()> {
    fn document(sample: &str, labelled: bool) -> Vec<u8> {
        let mut w = Writer::new();
        line(&mut w, 770.0, &[(56.0, "LabNorte. Informe de análisis clínicos")]);
        line(
            &mut w,
            750.0,
            &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
        );
        line(
            &mut w,
            730.0,
            &[(56.0, "Fecha de toma: 18/06/2026 08:15"), (350.0, sample)],
        );
        line(
            &mut w,
            if labelled { 647.0 } else { 575.0 },
            &[
                (56.0, "Prueba"),
                (245.0, "Resultado"),
                (340.0, "Unidades"),
                (415.0, "Valores de referencia"),
            ],
        );
        line(
            &mut w,
            629.0,
            &[(56.0, "Glucosa"), (245.0, "95"), (340.0, "mg/dL"), (415.0, "70 - 110")],
        );
        if !labelled {
            line(
                &mut w,
                611.0,
                &[(56.0, "Sodio"), (245.0, "142"), (340.0, "mmol/L"), (415.0, "135 - 145")],
            );
            line(
                &mut w,
                593.0,
                &[
                    (56.0, "Potasio"),
                    (245.0, "4,2"),
                    (340.0, "mmol/L"),
                    (415.0, "3,5 - 5,1"),
                ],
            );
            line(
                &mut w,
                557.0,
                &[
                    (56.0, "Creatinina"),
                    (245.0, "0,9"),
                    (340.0, "mg/dL"),
                    (415.0, "0,5 - 1,2"),
                ],
            );
        }
        w.finish().pdf
    }

    let e = env().await?;
    let mut c = e.conn().await?;
    let first = e
        .store_pdf(&mut c, &document("Muestra: LN-SYN-D1", true), "original.pdf")
        .await?;
    let opts = ImportOptions {
        threshold: 0.85,
        ocr: false,
    };
    let original = import_pdf_opts(&mut c, &e.blobs, first, false, opts).await?;
    assert_eq!(original.accepted, 1, "{}", original.to_value());

    let inferred = document("Muestra: LN-SYN-D2", false);
    let ext = extract(&inferred)?;
    assert_eq!(ext.template.as_ref().map(|t| t.id.as_str()), Some("es/labnorte"));
    let (spec, row) = ext.results()[0];
    assert_eq!(row.text("name"), "Glucosa");
    assert_eq!(spec.extractor, GENERIC.extractor);
    assert_eq!(row.conf(spec.prior), 0.854);
    let second = e.store_pdf(&mut c, &inferred, "inferred.pdf").await?;
    let summary = import_pdf_opts(&mut c, &e.blobs, second, false, opts).await?;
    let links: i64 = sqlx::query_scalar("select count(*) from observation_link where document_id = $1")
        .bind(second)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(links, 0, "{}", summary.to_value());
    let pending = items(&mut c, second, Some("candidate_row")).await?;
    assert!(
        pending
            .iter()
            .any(|item| item["payload"]["observation"]["printed_name"] == "Glucosa"
                && item["reasons"]
                    .as_array()
                    .is_some_and(|r| r.iter().any(|reason| reason == "duplicate"))),
        "{pending:?}"
    );
    Ok(())
}

fn glucose_report(sample: &str, values: &[&str], labelled: bool) -> Vec<u8> {
    glucose_report_with_status(sample, values, labelled, "")
}

fn glucose_report_with_status(sample: &str, values: &[&str], labelled: bool, status: &str) -> Vec<u8> {
    glucose_report_collected(sample, values, labelled, status, "18/06/2026 08:15")
}

fn glucose_report_collected(sample: &str, values: &[&str], labelled: bool, status: &str, collected: &str) -> Vec<u8> {
    let mut w = Writer::new();
    spanish_lab_heading(&mut w);
    if !status.is_empty() {
        line(&mut w, 770.0, &[(56.0, status)]);
    }
    line(
        &mut w,
        696.0,
        &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
    );
    let collected = format!("Fecha de toma: {collected}");
    line(&mut w, 678.0, &[(56.0, &collected), (350.0, sample)]);
    if labelled {
        line(
            &mut w,
            660.0,
            &[
                (56.0, "Prueba"),
                (244.0, "Resultado"),
                (340.0, "Unidad"),
                (430.0, "Referencia"),
            ],
        );
    }
    for (i, value) in values.iter().enumerate() {
        line(
            &mut w,
            642.0 - 18.0 * i as f64,
            &[(56.0, "Glucosa"), (244.0, value), (340.0, "mg/dL"), (430.0, "70 - 100")],
        );
    }
    w.finish().pdf
}

#[tokio::test]
async fn a_final_report_confirms_a_provisional_reading_through_a_copy() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let sample = "Muestra: RC-SYN-87";
    let pdf = glucose_report_with_status(sample, &["86"], true, "Informe provisional");
    let first = e.store_pdf(&mut c, &pdf, "preliminary.pdf").await?;
    let initial = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, first, false).await?;
    assert_eq!(initial.accepted, 1, "{initial:?}");
    let stored = obs(&mut c, first).await?;
    assert_eq!(stored[0]["status"], "provisional");
    let observation = uuid(&stored[0]["id"]);

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "copy"), "copy.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert!(obs(&mut c, copy).await?.is_empty());
    assert_eq!(copy_citations(&mut c, copy).await?, [("86".into(), observation)]);

    let pdf = glucose_report_with_status(sample, &["86"], true, "Informe final");
    let final_doc = e.store_pdf(&mut c, &pdf, "final.pdf").await?;
    let result = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, final_doc, false).await?;
    assert_eq!(copy_citations(&mut c, final_doc).await?, [("86".into(), observation)]);
    assert_eq!(obs(&mut c, first).await?[0]["status"], "current", "{result:?}");
    Ok(())
}

/// What the other transaction does with the provisional results while both imports wait.
#[derive(Clone, Copy, PartialEq)]
enum Meanwhile {
    Nothing,
    /// A third report confirms them.
    Confirms,
}

/// The process id of a session, as `pg_blocking_pids` tells it.
async fn pid(conn: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// Returns when `sessions` wait at the same moment, for `holder` or for each other, and tells how many of them wait for
/// the turn of the person's results. Nothing moves until `holder` ends, so the number stays the same until then.
async fn in_turn(e: &support::env::Env, sessions: &[i32], holder: i32) -> anyhow::Result<i64> {
    let mut watch = e.conn().await?;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let wait: bool = sqlx::query_scalar(
                "select bool_and(pg_blocking_pids(s) && ($1::int[] || $2::int)) from unnest($1::int[]) as s",
            )
            .bind(sessions)
            .bind(holder)
            .fetch_one(&mut *watch)
            .await?;
            if wait {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    let turn = format!("ownhealth:records:observation:{}", e.fam.profile("alex"));
    Ok(sqlx::query_scalar(
        "select count(*) from pg_locks where locktype = 'advisory' and pid = any($1) and not granted \
           and ((classid::bigint << 32) | objid::bigint) = hashtextextended($2, 0)",
    )
    .bind(sessions)
    .bind(turn)
    .fetch_one(&mut *watch)
    .await?)
}

/// Returns when the session `pid` waits for one of `holders`.
async fn waits_for(e: &support::env::Env, pid: i32, holders: &[i32]) -> anyhow::Result<()> {
    let mut watch = e.conn().await?;
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let waits: bool = sqlx::query_scalar("select pg_blocking_pids($1) && $2::int[]")
                .bind(pid)
                .bind(holders)
                .fetch_one(&mut *watch)
                .await?;
            if waits {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn lock_result(conn: &mut sqlx::PgConnection, result: uuid::Uuid) -> anyhow::Result<()> {
    sqlx::query("select 1 from observation where id = $1 for update")
        .bind(result)
        .execute(conn)
        .await?;
    Ok(())
}

/// A transaction that holds `results`, and its process id.
async fn holding(
    e: &support::env::Env,
    results: &[uuid::Uuid],
) -> anyhow::Result<(sqlx::Transaction<'static, sqlx::Postgres>, i32)> {
    let mut hold = e.db.pool.begin().await?;
    for id in results {
        lock_result(&mut hold, *id).await?;
    }
    let holder = pid(&mut hold).await?;
    Ok((hold, holder))
}

/// Imports `one` and `two` at the same moment. Another transaction holds `results` until each import waits for it or for
/// the other import. Then only one of them has the turn, or none when the other transaction took it first.
async fn import_together(
    e: &support::env::Env,
    results: &[uuid::Uuid],
    meanwhile: Meanwhile,
    (one, two): (uuid::Uuid, uuid::Uuid),
) -> anyhow::Result<()> {
    let (mut a, mut b) = (e.conn().await?, e.conn().await?);
    let (first, second) = (pid(&mut a).await?, pid(&mut b).await?);
    let (mut hold, holder) = holding(e, &[]).await?;
    if meanwhile == Meanwhile::Confirms {
        // an import takes its turn first
        ownhealth_core::lock_set::lock_record_writers(&mut hold, e.fam.profile("alex"), &["observation"]).await?;
    }
    for id in results {
        match meanwhile {
            Meanwhile::Nothing => lock_result(&mut hold, *id).await?,
            Meanwhile::Confirms => ownhealth_core::observations::confirm_observation(&mut hold, *id).await?,
        }
    }
    let release = async {
        let turns = in_turn(e, &[first, second], holder).await;
        hold.commit().await?;
        turns
    };
    let (one_done, two_done, turns) = tokio::join!(
        ownhealth_ingest_pdf::import_pdf(&mut a, &e.blobs, one, false),
        ownhealth_ingest_pdf::import_pdf(&mut b, &e.blobs, two, false),
        release,
    );
    let expected = if meanwhile == Meanwhile::Confirms { 2 } else { 1 };
    assert!(
        matches!(turns, Ok(n) if n == expected),
        "{expected} wait for the turn: {turns:?}, {one_done:?}, {two_done:?}"
    );
    assert!(
        one_done.is_ok() && two_done.is_ok(),
        "both imports finish: {one_done:?}, {two_done:?}"
    );
    Ok(())
}

/// Imports `last`, a final report that confirms the results `[x, y]` in this order, beside `other`, a report that only
/// cites them, `y` first. The final report has confirmed `x` and waits for `y` when the other one holds `y`, unless the
/// other one waits for its turn by then.
async fn import_crossed(
    e: &support::env::Env,
    [x, y]: [uuid::Uuid; 2],
    last: uuid::Uuid,
    other: uuid::Uuid,
) -> anyhow::Result<()> {
    let (mut a, mut b) = (e.conn().await?, e.conn().await?);
    let (confirms, cites) = (pid(&mut a).await?, pid(&mut b).await?);
    let (first, first_holder) = holding(e, &[x]).await?;
    // it cites `y` itself, and keeps others from doing so until it goes back to the savepoint
    let (mut second, second_holder) = holding(e, &[]).await?;
    sqlx::query("select 1 from observation where id = $1 for share")
        .bind(y)
        .execute(&mut *second)
        .await?;
    sqlx::query("savepoint cited").execute(&mut *second).await?;
    lock_result(&mut second, y).await?;
    let release = async {
        let other_waits = waits_for(e, cites, &[confirms, second_holder]).await;
        first.commit().await?;
        let reached = waits_for(e, confirms, &[second_holder]).await;
        sqlx::query("rollback to savepoint cited").execute(&mut *second).await?;
        let behind = waits_for(e, cites, &[confirms]).await;
        let confirming = waits_for(e, confirms, &[second_holder, cites]).await;
        second.commit().await?;
        other_waits.and(reached).and(behind).and(confirming)
    };
    let beside = async {
        waits_for(e, confirms, &[first_holder]).await?;
        anyhow::Ok(ownhealth_ingest_pdf::import_pdf(&mut b, &e.blobs, other, false).await?)
    };
    let (one_done, two_done, released) = tokio::join!(
        ownhealth_ingest_pdf::import_pdf(&mut a, &e.blobs, last, false),
        beside,
        release,
    );
    assert!(
        one_done.is_ok() && two_done.is_ok(),
        "both imports finish: {one_done:?}, {two_done:?}"
    );
    released
}

const PRELIMINARY: &str = "Informe provisional";
const FINAL: &str = "Informe final";

/// A stored report with these glucose values, of one sample. Its import has not run.
async fn edition(e: &support::env::Env, values: &[&str], status: &str, name: &str) -> anyhow::Result<uuid::Uuid> {
    let pdf = glucose_report_with_status("Muestra: RC-SYN-87", values, true, status);
    e.store_pdf(&mut *e.conn().await?, &reshared(&pdf, name), name).await
}

/// An imported preliminary report and its provisional results, in the order of `values`.
async fn preliminary(e: &support::env::Env, values: &[&str]) -> anyhow::Result<(uuid::Uuid, Vec<uuid::Uuid>)> {
    let doc = edition(e, values, PRELIMINARY, "preliminary.pdf").await?;
    let mut c = e.conn().await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    let mut stored = obs(&mut c, doc).await?;
    assert_eq!(stored.len(), values.len());
    assert!(stored.iter().all(|row| row["status"] == "provisional"), "{stored:?}");
    stored.sort_by_key(|row| values.iter().position(|value| row["printed_value"] == *value));
    Ok((doc, stored.iter().map(|row| uuid(&row["id"])).collect()))
}

/// The results of `first` are final, and `doc` has none of its own: each of its rows that is not in review cites one.
async fn assert_cites(
    e: &support::env::Env,
    first: uuid::Uuid,
    doc: uuid::Uuid,
    expected: &[(&str, uuid::Uuid)],
) -> anyhow::Result<()> {
    let mut c = e.conn().await?;
    assert!(obs(&mut c, doc).await?.is_empty());
    let expected: Vec<(String, uuid::Uuid)> = expected.iter().map(|(value, id)| (value.to_string(), *id)).collect();
    assert_eq!(copy_citations(&mut c, doc).await?, expected);
    let stored = obs(&mut c, first).await?;
    assert!(stored.iter().all(|row| row["status"] == "current"), "{stored:?}");
    Ok(())
}

#[tokio::test]
async fn two_final_reports_confirm_one_provisional_result_together() -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["86"]).await?;
    let one = edition(&e, &["86"], FINAL, "final.pdf").await?;
    let two = edition(&e, &["86"], FINAL, "final-copy.pdf").await?;
    import_together(&e, &ids, Meanwhile::Nothing, (one, two)).await?;
    for doc in [one, two] {
        assert_cites(&e, first, doc, &[("86", ids[0])]).await?;
    }
    Ok(())
}

/// Two final reports of one sample print the same two results in opposite order.
async fn opposite_order(meanwhile: Meanwhile) -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["86", "92"]).await?;
    let one = edition(&e, &["86", "92"], FINAL, "final.pdf").await?;
    let two = edition(&e, &["92", "86"], FINAL, "other-order.pdf").await?;
    import_together(&e, &ids, meanwhile, (one, two)).await?;
    assert_cites(&e, first, one, &[("86", ids[0]), ("92", ids[1])]).await?;
    assert_cites(&e, first, two, &[("92", ids[1]), ("86", ids[0])]).await
}

#[tokio::test]
async fn two_final_reports_confirm_two_results_in_opposite_order() -> anyhow::Result<()> {
    opposite_order(Meanwhile::Nothing).await
}

#[tokio::test]
async fn two_final_reports_cite_two_results_that_a_third_one_confirmed() -> anyhow::Result<()> {
    opposite_order(Meanwhile::Confirms).await
}

#[tokio::test]
async fn a_final_and_a_preliminary_report_share_two_results_in_opposite_order() -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["86", "92"]).await?;
    let one = edition(&e, &["86", "92"], FINAL, "final.pdf").await?;
    let two = edition(&e, &["92", "86"], PRELIMINARY, "other-order.pdf").await?;
    import_crossed(&e, [ids[0], ids[1]], one, two).await?;
    assert_cites(&e, first, one, &[("86", ids[0]), ("92", ids[1])]).await?;
    assert_cites(&e, first, two, &[("92", ids[1]), ("86", ids[0])]).await
}

/// The copy has the pages of the preliminary report, so it finds the results by their place on the page.
#[tokio::test]
async fn a_final_report_and_a_copy_share_two_results_in_opposite_order() -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["92", "86"]).await?;
    let one = edition(&e, &["86", "92"], FINAL, "final.pdf").await?;
    let two = edition(&e, &["92", "86"], PRELIMINARY, "copy.pdf").await?;
    import_crossed(&e, [ids[1], ids[0]], one, two).await?;
    assert_cites(&e, first, one, &[("86", ids[1]), ("92", ids[0])]).await?;
    assert_cites(&e, first, two, &[("92", ids[0]), ("86", ids[1])]).await
}

/// The first row changes the provisional result, and the second one repeats it.
#[tokio::test]
async fn two_final_reports_amend_and_confirm_one_result_together() -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["86"]).await?;
    let one = edition(&e, &["92", "86"], FINAL, "final.pdf").await?;
    let two = edition(&e, &["92", "86"], FINAL, "final-copy.pdf").await?;
    import_together(&e, &ids, Meanwhile::Nothing, (one, two)).await?;
    for doc in [one, two] {
        assert_cites(&e, first, doc, &[("86", ids[0])]).await?;
        let amended = items(&mut *e.conn().await?, doc, Some("amended_report")).await?;
        assert_eq!(amended.len(), 1, "{amended:?}");
        assert_eq!(amended[0]["payload"]["observation"]["printed_value"], "92");
        assert_eq!(uuid(&amended[0]["observation_id"]), ids[0]);
    }
    Ok(())
}

#[tokio::test]
async fn a_final_report_that_prints_a_row_twice_confirms_it_once() -> anyhow::Result<()> {
    let e = env().await?;
    let (first, ids) = preliminary(&e, &["86"]).await?;
    let doc = edition(&e, &["86", "86"], FINAL, "final.pdf").await?;
    let done = ownhealth_ingest_pdf::import_pdf(&mut *e.conn().await?, &e.blobs, doc, false).await;
    assert!(done.is_ok(), "the import finishes: {done:?}");
    assert_cites(&e, first, doc, &[("86", ids[0]), ("86", ids[0])]).await
}

/// The printed values of the live results of `doc`, and those of its open cards.
async fn kept(e: &support::env::Env, doc: uuid::Uuid) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let mut c = e.conn().await?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let live = |row: &&Value| row["status"] == "current" || row["status"] == "provisional";
    let stored = obs(&mut c, doc).await?;
    let mut results: Vec<String> = stored
        .iter()
        .filter(live)
        .map(|row| text(&row["printed_value"]))
        .collect();
    let cards = items(&mut c, doc, None).await?;
    let open = cards.iter().filter(|item| item["status"] == "open");
    let mut waiting: Vec<String> = open
        .map(|item| text(&item["payload"]["observation"]["printed_value"]))
        .collect();
    results.sort();
    waiting.sort();
    Ok((results, waiting))
}

/// A withdrawal takes the results of its file in the order of their ids, and a copy cites them in the order of the page.
#[tokio::test]
async fn a_copy_is_read_beside_the_withdrawal_of_its_original() -> anyhow::Result<()> {
    let pdf = glucose_report("Muestra: RC-SYN-87", &["86", "92"], true);
    let mut found = None;
    // the ids are random: the two orders differ in one of two tries
    for _ in 0..20 {
        let e = env().await?;
        let first = e.store_pdf(&mut *e.conn().await?, &pdf, "original.pdf").await?;
        ownhealth_ingest_pdf::import_pdf(&mut *e.conn().await?, &e.blobs, first, false).await?;
        let stored = obs(&mut *e.conn().await?, first).await?;
        assert_eq!(stored.len(), 2, "{stored:?}");
        let of = |value: &str| {
            stored
                .iter()
                .find(|row| row["printed_value"] == value)
                .map(|row| uuid(&row["id"]))
        };
        if of("86") > of("92") {
            found = Some((e, first, [of("86"), of("92")]));
            break;
        }
    }
    let (e, first, ids) = found.ok_or_else(|| anyhow::anyhow!("the results always had the order of the page"))?;
    let ids: Vec<uuid::Uuid> = ids.into_iter().flatten().collect();
    let copy = e
        .store_pdf(&mut *e.conn().await?, &reshared(&pdf, "copy"), "copy.pdf")
        .await?;

    let (mut a, mut b) = (e.conn().await?, e.conn().await?);
    let (reads, withdraws) = (pid(&mut a).await?, pid(&mut b).await?);
    let (hold, holder) = holding(&e, &ids).await?;
    let withdrawal = async {
        waits_for(&e, reads, &[holder]).await?;
        anyhow::Ok(ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut b, first, "test").await?)
    };
    let release = async {
        let turns = in_turn(&e, &[reads, withdraws], holder).await;
        hold.commit().await?;
        turns
    };
    let (read, withdrawn, turns) = tokio::join!(
        ownhealth_ingest_pdf::import_pdf(&mut a, &e.blobs, copy, false),
        withdrawal,
        release,
    );
    assert!(
        matches!(turns, Ok(1)),
        "the withdrawal waits for the turn: {turns:?}, {read:?}, {withdrawn:?}"
    );
    assert!(
        read.is_ok() && withdrawn.is_ok(),
        "the import and the withdrawal finish: {read:?}, {withdrawn:?}"
    );
    assert_eq!(kept(&e, first).await?, (vec![], vec![]));
    let (results, cards) = kept(&e, copy).await?;
    let mut rows = [results, cards].concat();
    rows.sort();
    assert_eq!(rows, ["86", "92"], "each row of the copy has a result or a card, once");
    Ok(())
}

/// A report with these rows: name, value, unit and range.
fn panel(rows: &[[&str; 4]]) -> Vec<u8> {
    let mut w = Writer::new();
    spanish_lab_heading(&mut w);
    line(
        &mut w,
        696.0,
        &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
    );
    line(
        &mut w,
        678.0,
        &[(56.0, "Fecha de toma: 18/06/2026 08:15"), (350.0, "Muestra: RC-SYN-87")],
    );
    let columns = ["Prueba", "Resultado", "Unidad", "Referencia"];
    for (i, cells) in [columns].iter().chain(rows).enumerate() {
        let places = [56.0, 244.0, 340.0, 430.0];
        let cells: Vec<(f64, &str)> = places.into_iter().zip(cells.iter().copied()).collect();
        line(&mut w, 660.0 - 18.0 * i as f64, &cells);
    }
    w.finish().pdf
}

/// A move changes the row of its file more than once, and the database then checks the report that the file names. An
/// import of that report holds it and wants the same turn.
#[tokio::test]
async fn a_report_is_read_again_beside_the_move_of_the_one_that_names_it() -> anyhow::Result<()> {
    let e = env().await?;
    let rows = [
        ["Glucosa", "86", "mg/dL", "70 - 100"],
        ["Ferritina", "45", "ng/mL", "10 - 291"],
        ["Sodio", "141", "mmol/L", "136 - 145"],
    ];
    let mut docs = Vec::new();
    for (rows, name) in [(&rows[..2], "first.pdf"), (&rows[..], "later.pdf")] {
        let doc = e.store_pdf(&mut *e.conn().await?, &panel(rows), name).await?;
        ownhealth_ingest_pdf::import_pdf(&mut *e.conn().await?, &e.blobs, doc, false).await?;
        docs.push(doc);
    }
    let (first, later) = (docs[0], docs[1]);
    let named: Option<uuid::Uuid> = sqlx::query_scalar("select supersedes_document from document where id = $1")
        .bind(later)
        .fetch_one(&mut *e.conn().await?)
        .await?;
    assert_eq!(named, Some(first));
    let own = obs(&mut *e.conn().await?, later).await?;
    assert_eq!(own.len(), 1, "{own:?}");

    let (mut a, mut b) = (e.conn().await?, e.conn().await?);
    let (moves, reads) = (pid(&mut a).await?, pid(&mut b).await?);
    let (hold, holder) = holding(&e, &[uuid(&own[0]["id"])]).await?;
    let again = async {
        waits_for(&e, moves, &[holder]).await?;
        anyhow::Ok(ownhealth_ingest_pdf::import_pdf(&mut b, &e.blobs, first, true).await?)
    };
    let release = async {
        let both_wait = waits_for(&e, reads, &[moves, holder]).await;
        hold.commit().await?;
        both_wait
    };
    let (to, by) = (e.fam.profile("carmen"), e.fam.user("alex"));
    let (moved, read, released) = tokio::join!(
        ownhealth_ingest_pdf::assign_document_as_system(&mut a, &e.blobs, later, to, by, None),
        again,
        release,
    );
    assert!(
        moved.is_ok() && read.is_ok(),
        "the move and the import finish: {moved:?}, {read:?}"
    );
    released?;
    assert_eq!(kept(&e, later).await?, (vec![], vec![]));
    assert_eq!(kept(&e, first).await?, (vec!["45".into(), "86".into()], vec![]));
    Ok(())
}

#[tokio::test]
async fn a_sample_edition_matches_distinct_readings_and_leaves_an_ambiguous_amendment_open() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let sample = "Muestra: RC-SYN-87";
    let pdf = glucose_report(sample, &["86", "92"], true);
    let first = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    let initial = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, first, false).await?;
    assert_eq!(initial.accepted, 2, "{initial:?}");
    let mut stored = obs(&mut c, first).await?;
    stored.sort_by_key(|row| row["printed_value"].as_str().unwrap_or_default().to_string());
    assert_eq!(stored[0]["alias_group"], stored[1]["alias_group"]);

    let pdf = glucose_report_with_status(sample, &["86", "92", "94"], true, "Informe final");
    let doc = e.store_pdf(&mut c, &pdf, "final.pdf").await?;
    let result = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        items(&mut c, doc, Some("amended_report")).await?.is_empty(),
        "{result:?}"
    );
    assert_eq!(
        copy_citations(&mut c, doc).await?,
        [
            ("86".into(), uuid(&stored[0]["id"])),
            ("92".into(), uuid(&stored[1]["id"]))
        ]
    );
    let candidates = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(candidates.len(), 1, "{result:?}");
    assert_eq!(candidates[0]["payload"]["observation"]["printed_value"], "94");
    assert_eq!(candidates[0]["status"], "open");
    assert!(candidates[0]["observation_id"].is_null());
    Ok(())
}

#[tokio::test]
async fn an_exact_result_from_a_different_sample_below_edition_overlap_is_reviewed() -> anyhow::Result<()> {
    let mut w = Writer::new();
    spanish_lab_heading(&mut w);
    line(
        &mut w,
        696.0,
        &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
    );
    line(
        &mut w,
        678.0,
        &[(56.0, "Fecha de toma: 18/06/2026 08:15"), (350.0, "Muestra: RC-SYN-87")],
    );
    result_header(&mut w, 666.0);
    for (y, name, value, unit, range) in [
        (648.0, "Glucosa", "86", "mg/dL", "70 - 100"),
        (630.0, "Ferritina", "45", "ng/mL", "30 - 400"),
        (612.0, "Sodio", "141", "mmol/L", "135 - 145"),
    ] {
        line(
            &mut w,
            y,
            &[(56.0, name), (245.0, value), (340.0, unit), (415.0, range)],
        );
    }
    let e = env().await?;
    let mut c = e.conn().await?;
    let original = e.store_pdf(&mut c, &w.finish().pdf, "panel.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    assert_eq!(summary.accepted, 3, "{summary:?}");
    let incoming = glucose_report("Muestra: RC-SYN-88", &["86"], true);
    let doc = e.store_pdf(&mut c, &incoming, "different-sample.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(copy_citations(&mut c, doc).await?.is_empty(), "{summary:?}");
    let (same_time, distinct_samples): (bool, bool) = sqlx::query_as(
        "select a.collected_at = b.collected_at, a.flags->>'sample_hash' <> b.flags->>'sample_hash'
         from document a, document b
         where a.id = $1 and b.id = $2",
    )
    .bind(original)
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert!(same_time && distinct_samples);
    let review = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(review.len(), 1, "{summary:?}");
    assert_eq!(review[0]["payload"]["observation"]["printed_value"], "86");
    let stored: uuid::Uuid =
        sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
            .bind(original)
            .fetch_one(&mut *c)
            .await?;
    assert!(
        review[0]["payload"]["checks"]
            .as_array()
            .expect("candidate checks")
            .contains(&json!({
                "name": "duplicate",
                "ok": false,
                "detail": format!("the same reading is stored for a different printed sample ID ({stored})"),
                "reason": "duplicate"
            }))
    );
    Ok(())
}

fn reshared(pdf: &[u8], marker: &str) -> Vec<u8> {
    [pdf, b"\n%", marker.as_bytes(), b"\n"].concat()
}

/// The candidate, citation and observation link must all name the same row's source.
async fn copy_citations(c: &mut sqlx::PgConnection, doc: uuid::Uuid) -> anyhow::Result<Vec<(String, uuid::Uuid)>> {
    Ok(sqlx::query_as(
        "select c.cells->'value'->>'text', l.observation_id
         from observation_link l join src s on s.id = l.src_id
         join candidate_row c on c.id = s.candidate_row_id
         where l.document_id = $1 and s.document_id = $1 and c.state = 'confirmed'
           and c.observation_id = l.observation_id and s.page_no = c.page_no and s.bbox = c.bbox
         order by c.page_no, c.bbox[2]",
    )
    .bind(doc)
    .fetch_all(c)
    .await?)
}

#[tokio::test]
async fn a_copy_cites_the_value_edited_in_review_and_follows_later_corrections() -> anyhow::Result<()> {
    use ownhealth_core::observations::{EffectiveTiming, ObservationIn, correct_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let e = env().await?;
    let mut c = e.conn().await?;
    let user = e.fam.user("alex");
    let pdf = glucose_report("", &["8600"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let review = items(&mut c, original, Some("candidate_row")).await?;
    assert_eq!(review.len(), 1);
    // the canonical value is derived from the edited value, never edited itself
    let edit = json!({"printed_value": "86", "value_num": "86"});
    let accepted = accept(&mut c, uuid(&review[0]["id"]), user, Some(&edit)).await?;
    assert_eq!(accepted.len(), 1);

    let first = e.store_pdf(&mut c, &reshared(&pdf, "first"), "first-copy.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, first, false).await?;
    assert!(items(&mut c, first, Some("amended_report")).await?.is_empty());
    assert_eq!(copy_citations(&mut c, first).await?, [("8600".into(), accepted[0])]);

    let previous = get_observation(&mut c, accepted[0]).await?.expect("accepted result");
    let mut new = ObservationIn::from_json(review[0]["payload"]["observation"].clone())?;
    new.printed_value = "88".into();
    new.value_num = Some(Decimal::from(88));
    new.value_canonical = new.value_num;
    let timing = EffectiveTiming::unspecified(new.effective_at);
    let current = correct_observation(
        &mut c,
        &previous,
        new,
        &SrcRef::New(SrcIn::manual(Some(user))),
        "Corrected after checking the synthetic report",
        user,
        &timing,
    )
    .await?;

    let second = e
        .store_pdf(&mut c, &reshared(&pdf, "second"), "second-copy.pdf")
        .await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, second, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 0, 1),
        "{summary:?}"
    );
    assert_eq!(copy_citations(&mut c, second).await?, [("8600".into(), current.id)]);
    assert_eq!(items(&mut c, second, Some("amended_report")).await?.len(), 0);
    Ok(())
}

#[tokio::test]
async fn a_copy_keeps_distinct_result_positions_in_the_same_analyte_group() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let mut stored = obs(&mut c, original).await?;
    stored.sort_by_key(|row| row["printed_value"].as_str().unwrap_or_default().to_string());
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0]["alias_group"], stored[1]["alias_group"]);

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "curve"), "curve-copy.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        copy_citations(&mut c, copy).await?,
        [
            ("86".into(), uuid(&stored[0]["id"])),
            ("92".into(), uuid(&stored[1]["id"]))
        ]
    );
    Ok(())
}

/// A stored result whose report fails the dates check (here a collection date in the future that
/// a person accepted anyway) is no evidence for a copy whose own dates fail the same way: the
/// copy's row waits for a person instead of citing the stored result.
#[tokio::test]
async fn a_copy_whose_dates_now_fail_waits_instead_of_citing_the_stored_result() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report_collected("", &["86"], true, "", "18/06/2099 08:15");
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let held = items(&mut c, original, Some("candidate_row")).await?;
    assert_eq!(held.len(), 1, "a future collection date waits for review");
    accept(&mut c, uuid(&held[0]["id"]), e.fam.user("alex"), None).await?;
    assert_eq!(obs(&mut c, original).await?.len(), 1);

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "later"), "later-copy.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!((summary.accepted, summary.skipped), (0, 0), "{summary:?}");
    assert!(copy_citations(&mut c, copy).await?.is_empty());
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1, "{summary:?}");
    let checks = pending[0]["payload"]["checks"].as_array().expect("checks");
    assert!(
        checks.iter().any(|ch| ch["name"] == "dates" && ch["ok"] == false),
        "{checks:?}"
    );
    assert!(
        checks
            .iter()
            .any(|ch| ch["name"] == "edition" && ch["reason"] == "duplicate"),
        "{checks:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_copy_cites_inferred_rows_accepted_in_review() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92"], false);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let review = items(&mut c, original, Some("candidate_row")).await?;
    assert_eq!(review.len(), 2);
    for item in review {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }

    let copy = e
        .store_pdf(&mut c, &reshared(&pdf, "inferred"), "inferred-copy.pdf")
        .await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 0, 2),
        "{summary:?}"
    );
    assert_eq!(copy_citations(&mut c, copy).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_copy_cites_accepted_rows_and_queues_rows_still_in_review() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92"], false);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    assert_eq!(summary.queued, 2, "{summary:?}");
    let review = items(&mut c, original, Some("candidate_row")).await?;
    let item = review
        .iter()
        .find(|item| item["payload"]["observation"]["printed_value"] == "86")
        .expect("the first reading waits for review");
    let accepted = accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "review"), "copy.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 1),
        "{summary:?}"
    );
    assert_eq!(summary.reasons.get("copy_row_unmatched"), Some(&1));
    assert_eq!(copy_citations(&mut c, copy).await?, [("86".into(), accepted[0])]);
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["payload"]["observation"]["printed_value"], "92");
    assert_unmatched_copy_item(&pending[0]);
    Ok(())
}

#[tokio::test]
async fn a_copy_reuses_approved_positions_from_multiple_equivalent_copies() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92", "94"], false);

    let mut approved = Vec::new();
    for (name, value) in [("original", "86"), ("second", "92")] {
        let doc = e
            .store_pdf(&mut c, &reshared(&pdf, name), &format!("{name}.pdf"))
            .await?;
        ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
        let pending = items(&mut c, doc, Some("candidate_row")).await?;
        let item = pending
            .iter()
            .find(|item| item["payload"]["observation"]["printed_value"] == value)
            .expect("the result is still open for review on this copy");
        let accepted = accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
        approved.push((value.to_string(), accepted[0]));
    }

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "third"), "third.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(copy_citations(&mut c, copy).await?, approved, "{summary:?}");
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 2),
        "{summary:?}"
    );
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["payload"]["observation"]["printed_value"], "94");
    assert_unmatched_copy_item(&pending[0]);
    Ok(())
}

fn assert_unmatched_copy_item(item: &Value) {
    assert_eq!(item["status"], "open");
    let reasons = item["reasons"].as_array().expect("review reasons");
    assert!(reasons.contains(&json!("duplicate")), "{reasons:?}");
    let checks = item["payload"]["checks"].as_array().expect("review checks");
    assert!(
        checks.contains(&json!({
            "name": "edition",
            "ok": false,
            "reason": "duplicate",
            "detail": "the original report has no stored result for this row"
        })),
        "{checks:?}"
    );
}

#[tokio::test]
async fn a_copy_queues_a_retracted_reading_without_restoring_it() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    let initial = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    assert_eq!(initial.accepted, 1, "{initial:?}");
    let stored = obs(&mut c, original).await?;
    assert_eq!(stored[0]["status"], "current");
    retract_observation(&mut c, uuid(&stored[0]["id"]), "entered in error").await?;

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "retracted"), "copy.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 0),
        "{summary:?}"
    );
    assert!(obs(&mut c, copy).await?.is_empty());
    assert_eq!(obs(&mut c, original).await?[0]["status"], "retracted");
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_unmatched_copy_item(&pending[0]);
    Ok(())
}

#[tokio::test]
async fn a_copy_queues_a_rejected_reading() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    let strict = ImportOptions {
        threshold: 1.0,
        ocr: false,
    };
    let initial = import_pdf_opts(&mut c, &e.blobs, original, false, strict).await?;
    assert_eq!((initial.accepted, initial.queued), (0, 1), "{initial:?}");
    let review = items(&mut c, original, Some("candidate_row")).await?;
    reject(&mut c, uuid(&review[0]["id"]), e.fam.user("alex"), "wrong reading").await?;
    assert_eq!(
        items(&mut c, original, Some("candidate_row")).await?[0]["status"],
        "rejected"
    );

    let copy = e.store_pdf(&mut c, &reshared(&pdf, "rejected"), "copy.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 0),
        "{summary:?}"
    );
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_unmatched_copy_item(&pending[0]);
    Ok(())
}

#[tokio::test]
async fn a_copy_queues_a_reading_pending_amendment_review() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let sample = "Muestra: RC-SYN-87";
    let first_pdf = glucose_report(sample, &["86"], true);
    let first = e.store_pdf(&mut c, &first_pdf, "first.pdf").await?;
    let initial = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, first, false).await?;
    assert_eq!(initial.accepted, 1, "{initial:?}");

    let amended_pdf = glucose_report(sample, &["92"], true);
    let amended = e.store_pdf(&mut c, &amended_pdf, "amended.pdf").await?;
    let amendment = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, amended, false).await?;
    assert_eq!(amendment.reasons.get("amended_value"), Some(&1));
    let amended_items = items(&mut c, amended, Some("amended_report")).await?;
    assert_eq!(amended_items.len(), 1);
    assert_eq!(amended_items[0]["status"], "open");

    let copy = e
        .store_pdf(&mut c, &reshared(&amended_pdf, "amendment"), "copy.pdf")
        .await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 0),
        "{summary:?}"
    );
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_unmatched_copy_item(&pending[0]);
    assert_eq!(obs(&mut c, first).await?[0]["status"], "current");
    Ok(())
}

#[tokio::test]
async fn resharing_a_report_without_a_successful_run_routes_its_rows() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92"], false);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let run = sqlx::query_scalar("select id from extraction_run where document_id = $1")
        .bind(original)
        .fetch_one(&mut *c)
        .await?;
    finish_extraction_run(&mut c, run, "failed", Some("simulated extraction failure")).await?;

    let shared = e.store_pdf(&mut c, &reshared(&pdf, "retry"), "shared.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, shared, false).await?;
    assert_eq!((summary.accepted, summary.skipped), (0, 0), "{summary:?}");
    assert!(!summary.reasons.contains_key("copy_row_unmatched"));
    assert_eq!(items(&mut c, shared, Some("candidate_row")).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn resharing_a_report_requires_the_latest_successful_run_to_match_the_config() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86", "92"], false);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    for item in items(&mut c, original, Some("candidate_row")).await? {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }
    assert_eq!(obs(&mut c, original).await?.len(), 2);
    let latest = create_extraction_run(&mut c, original, "rules", "other", &[0; 32], None, None).await?;
    finish_extraction_run(&mut c, latest, "done", None).await?;

    let shared = e
        .store_pdf(&mut c, &reshared(&pdf, "different config"), "shared.pdf")
        .await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, shared, false).await?;
    assert_eq!((summary.accepted, summary.skipped), (0, 0), "{summary:?}");
    assert!(!summary.reasons.contains_key("copy_row_unmatched"));
    assert!(copy_citations(&mut c, shared).await?.is_empty());
    assert_eq!(items(&mut c, shared, Some("candidate_row")).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_copy_only_cites_positions_read_with_matching_extraction_settings() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("", &["86"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    let initial = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    assert_eq!(initial.accepted, 1, "{initial:?}");

    // Only the older run produced a result at this position. The latest run makes
    // the document eligible as a copy, but cannot lend its settings to the older row.
    let old_config = [0_u8; 32];
    let current_config = extract(&pdf)?.config_hash();
    assert_ne!(old_config.as_slice(), current_config);
    sqlx::query("update extraction_run set config_hash = $2 where document_id = $1")
        .bind(original)
        .bind(old_config.as_slice())
        .execute(&mut *c)
        .await?;
    let latest = create_extraction_run(&mut c, original, "rules", "current", &current_config, None, None).await?;
    finish_extraction_run(&mut c, latest, "done", None).await?;

    let copy = e
        .store_pdf(&mut c, &reshared(&pdf, "configuration"), "copy.pdf")
        .await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(summary.reasons.get("copy_row_unmatched"), Some(&1), "{summary:?}");
    assert_eq!(
        (summary.accepted, summary.queued, summary.skipped),
        (0, 1, 0),
        "{summary:?}"
    );
    assert!(copy_citations(&mut c, copy).await?.is_empty());
    let pending = items(&mut c, copy, Some("candidate_row")).await?;
    assert_eq!(pending.len(), 1);
    assert_unmatched_copy_item(&pending[0]);
    Ok(())
}

#[tokio::test]
async fn a_copy_with_a_sample_id_adds_a_citation_without_superseding_the_original() -> anyhow::Result<()> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pdf = glucose_report("Muestra: ROUND8-SYN-COPY", &["86"], true);
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    let stored = obs(&mut c, original).await?;
    assert_eq!(stored.len(), 1);

    let copy = e
        .store_pdf(&mut c, &reshared(&pdf, "sample"), "sample-copy.pdf")
        .await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, copy, false).await?;
    assert_eq!(
        copy_citations(&mut c, copy).await?,
        [("86".into(), uuid(&stored[0]["id"]))]
    );
    let (sample, supersedes): (Option<String>, Option<uuid::Uuid>) =
        sqlx::query_as("select flags->>'sample_hash', supersedes_document from document where id = $1")
            .bind(copy)
            .fetch_one(&mut *c)
            .await?;
    assert!(sample.is_some());
    assert_eq!(supersedes, None);
    Ok(())
}

#[tokio::test]
async fn uncertain_rows_or_editions_cannot_confirm_earlier_results_without_review() -> anyhow::Result<()> {
    fn edition(labelled: bool, preliminary: bool, sample: &str) -> Vec<u8> {
        let mut w = Writer::new();
        let title = if preliminary {
            "LabNorte. Informe provisional de análisis clínicos"
        } else {
            "LabNorte. Informe final de análisis clínicos"
        };
        line(&mut w, 770.0, &[(56.0, title)]);
        line(
            &mut w,
            750.0,
            &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
        );
        line(
            &mut w,
            730.0,
            &[(56.0, "Fecha de toma: 18/06/2026 08:15"), (350.0, sample)],
        );
        line(
            &mut w,
            if labelled { 647.0 } else { 575.0 },
            &[
                (56.0, "Prueba"),
                (245.0, "Resultado"),
                (340.0, "Unidades"),
                (415.0, "Valores de referencia"),
            ],
        );
        line(
            &mut w,
            629.0,
            &[(56.0, "Glucosa"), (245.0, "95"), (340.0, "mg/dL"), (415.0, "70 - 110")],
        );
        line(
            &mut w,
            611.0,
            &[(56.0, "Sodio"), (245.0, "142"), (340.0, "mmol/L"), (415.0, "135 - 145")],
        );
        w.finish().pdf
    }

    for (labelled, sample_matches, preliminary) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, false, true),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let previous_sample = "Muestra: LN-SYN-E1";
        let first = e
            .store_pdf(&mut c, &edition(true, true, previous_sample), "preliminary.pdf")
            .await?;
        let opts = ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        };
        let initial = import_pdf_opts(&mut c, &e.blobs, first, false, opts).await?;
        assert_eq!(initial.accepted, 2, "{}", initial.to_value());
        let final_sample = if sample_matches { previous_sample } else { "" };
        let final_pdf = edition(labelled, preliminary, final_sample);
        let ext = extract(&final_pdf)?;
        assert_eq!(ext.results().len(), 2);
        assert!(
            ext.results()
                .iter()
                .all(|(spec, row)| (row.conf(spec.prior) >= DEFAULT_THRESHOLD) == labelled)
        );
        let second = e.store_pdf(&mut c, &final_pdf, "final.pdf").await?;
        let result = import_pdf_opts(&mut c, &e.blobs, second, false, opts).await?;
        assert_eq!(result.accepted, 0);
        let old = obs(&mut c, first).await?;
        assert!(old.iter().all(|row| row["status"] == "provisional"));
        let supersedes: Option<uuid::Uuid> =
            sqlx::query_scalar("select supersedes_document from document where id = $1")
                .bind(second)
                .fetch_one(&mut *c)
                .await?;
        let linked = sample_matches || labelled;
        assert_eq!(supersedes, linked.then_some(first));
        let is_amendment = labelled || sample_matches;
        let kind = if is_amendment {
            "amended_report"
        } else {
            "candidate_row"
        };
        let queued = items(&mut c, second, Some(kind)).await?;
        assert_eq!(queued.len(), 2);
        if is_amendment {
            let old_id = uuid(&queued[0]["observation_id"]);
            accept(&mut c, uuid(&queued[0]["id"]), e.fam.user("alex"), None).await?;
            let accepted = obs(&mut c, second).await?;
            assert_eq!(accepted.len(), 1);
            let status = if preliminary { "provisional" } else { "current" };
            assert_eq!(accepted[0]["status"], status);
            assert_eq!(uuid(&accepted[0]["supersedes"]), old_id);
            let old_status: String = sqlx::query_scalar("select status from observation where id = $1")
                .bind(old_id)
                .fetch_one(&mut *c)
                .await?;
            assert_eq!(old_status, "superseded");
            assert_eq!(
                obs(&mut c, first)
                    .await?
                    .iter()
                    .filter(|row| row["status"] == "provisional")
                    .count(),
                1
            );
        }
    }
    Ok(())
}

#[test]
fn hospital_immunology_with_touching_qualitative_result() -> anyhow::Result<()> {
    let ana = "Ac. Anti-Nucleares (Hep-2) IFA";
    let anoes = "Ac. asociados a Hepatopatías y Gastropatías (ANOES)";
    for (ana_value, annotation, overlap) in [
        ("Negativo (AC-0)", "AC-0", false),
        ("Positivo 1/320 (AC-4)", "AC-4", true),
    ] {
        let mut w = report("Servicio de Microbiología / Inmunología");
        line(
            &mut w,
            673.0,
            &[(56.0, "Edad: 38   Sexo: F   NASS: SYN-1129   CIP: SYN-4821")],
        );
        line(
            &mut w,
            657.0,
            &[(
                56.0,
                "Médico solicitante: Sam Rivera   Servicio: Consultas   Cama: S-24",
            )],
        );
        line(
            &mut w,
            638.0,
            &[(280.0, "Resultado"), (389.0, "Unidad"), (455.0, "Rango de referencia")],
        );
        line(&mut w, 620.0, &[(56.0, ana), (282.0, ana_value)]);
        if overlap {
            let edge = 56.0 + text_width(anoes, Font::Regular, 10.0);
            line(&mut w, 602.0, &[(56.0, anoes)]);
            line(&mut w, 603.0, &[(edge - 4.5, "Negativo")]);
        } else {
            line(&mut w, 602.0, &[(56.0, &format!("{anoes}Negativo"))]);
        }
        line(&mut w, 556.0, &[(56.0, "DUPLICADO")]);
        line(&mut w, 542.0, &[(56.0, "Fecha de firma: 20/06/2026   Página 1 de 1")]);
        let ext = checked(w)?;
        assert_eq!(cells(&ext), [[ana, ana_value, "", ""], [anoes, "Negativo", "", ""]]);
        assert_eq!(ext.results()[0].1.text("annotation"), annotation);
        assert_inferred(&ext);
    }
    Ok(())
}

#[test]
fn inferred_header_with_no_rows_leaves_manual_entry_available() -> anyhow::Result<()> {
    let mut w = report("Serología de laboratorio");
    line(
        &mut w,
        648.0,
        &[(56.0, "Serología"), (340.0, "Unidades"), (430.0, "Val. referencia")],
    );
    line(&mut w, 630.0, &[(56.0, "Validado por")]);
    line(
        &mut w,
        612.0,
        &[(56.0, "Glucosa"), (244.0, "86"), (340.0, "mg/dL"), (430.0, "70 - 100")],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(
        ownhealth_ingest_pdf::tables::extract_page(&ext.pdf.pages[0], &GENERIC).headers,
        1
    );
    assert!(ext.results().is_empty());
    assert_eq!(ext.no_table_pages, [1]);
    Ok(())
}

#[test]
fn unlabelled_single_row_requires_a_known_separated_unit() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    line(
        &mut w,
        620.0,
        &[(56.0, "Glucosa"), (244.0, "86"), (340.0, "nota"), (430.0, "70 - 100")],
    );
    let ext = extract(&w.finish().pdf)?;
    assert!(ext.results().is_empty());
    assert_eq!(ext.no_table_pages, [1]);
    Ok(())
}

#[test]
fn unlabelled_shifted_unit_cannot_consume_the_next_result() {
    let words = [
        PWord::new("Glucosa", 50.0, 170.0, 88.0, 180.0),
        PWord::new("76", 225.0, 170.0, 235.0, 180.0),
        PWord::new("mg/dL", 243.0, 170.0, 269.0, 180.0),
        PWord::new("70 - 100", 430.0, 170.0, 473.0, 180.0),
        PWord::new("Calcio", 50.0, 188.0, 88.0, 198.0),
        PWord::new("9,6", 245.0, 188.0, 257.0, 198.0),
        PWord::new("mg/dL", 325.0, 188.0, 351.0, 198.0),
        PWord::new("8,0 - 11,0", 430.0, 188.0, 474.0, 198.0),
    ];
    let page = PageModel {
        page_no: 1,
        width: 595.0,
        height: 842.0,
        words: words.into(),
        text_layer_ok: true,
        flags: Default::default(),
    };
    let rows = extract_unlabelled(&page, &GENERIC, None).expect("aligned rows");
    let fields: Vec<_> = rows.iter().map(|r| [r.text("value"), r.text("unit")]).collect();
    assert_eq!(fields, [["76", "mg/dL"], ["9,6", "mg/dL"]]);
}

fn numeric_seed(w: &mut Writer, y: f64, name: &str) {
    line(
        w,
        y,
        &[(56.0, name), (244.0, "86"), (340.0, "mg/dL"), (430.0, "70 - 100")],
    );
}

#[test]
fn unlabeled_table_stops_at_a_standalone_validation_line() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    numeric_seed(&mut w, 648.0, "Glucosa");
    numeric_seed(&mut w, 630.0, "Prueba de control");
    line(&mut w, 612.0, &[(56.0, "Validado por")]);
    numeric_seed(&mut w, 594.0, "Código administrativo");
    let ext = checked(w)?;
    assert_eq!(ext.results().len(), 2);
    Ok(())
}

#[test]
fn unlabelled_lab_page_after_two_cover_pages() -> anyhow::Result<()> {
    let mut w = Writer::new();
    for _ in 0..2 {
        w.paragraph(
            "General correspondence and procedural information for all visitors of the practice. \
             Please speak with the office around the corner if you have a question about our opening hours.",
            Font::Regular,
            10.0,
            13.0,
        );
        w.new_page();
    }
    w.paragraph("Informe de resultados de laboratorio", Font::Bold, 12.0, 18.0);
    w.paragraph(
        "Paciente: Alex Rivera   Fecha de toma: 14/05/2026   Muestra: SYN-64",
        Font::Regular,
        10.0,
        13.0,
    );
    w.paragraph(
        "Servicio de análisis clínicos. Muestras de control para verificar las unidades y las referencias.",
        Font::Regular,
        10.0,
        13.0,
    );
    numeric_seed(&mut w, 648.0, "Glucosa");
    numeric_seed(&mut w, 630.0, "Prueba de control");
    let ext = extract(&w.finish().pdf)?;
    assert!(ext.pdf.pages[2].text_layer_ok);
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert_eq!(ext.locale(), "es");
    assert_eq!(ext.results().len(), 2);
    assert!(ext.results().iter().all(|(_, row)| row.page_no == 3));
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn split_titre_retains_the_glued_denominator_flag() -> anyhow::Result<()> {
    let mut w = report("Serología de laboratorio");
    result_header(&mut w, 648.0);
    line(
        &mut w,
        629.0,
        &[
            (56.0, "Anticuerpo de patrón"),
            (244.0, "1"),
            (257.0, ":"),
            (266.0, "640*"),
        ],
    );
    let ext = checked(w)?;
    let row = ext.results()[0].1;
    assert_eq!(row.text("value"), "1 : 640");
    assert_eq!(row.text("flag"), "*");
    assert_eq!(row.text("unit"), "");
    Ok(())
}

#[test]
fn a_reference_continuation_cannot_cross_a_section_heading() -> anyhow::Result<()> {
    let mut w = report("Informe de laboratorio");
    result_header(&mut w, 668.0);
    numeric_seed(&mut w, 648.0, "Glucosa");
    line(&mut w, 630.0, &[(56.0, "SEROLOGÍA")]);
    line(&mut w, 619.0, &[(430.0, "Límite complementario")]);
    let ext = checked(w)?;
    assert_eq!(ext.results()[0].1.text("ref_range"), "70 - 100");
    Ok(())
}

#[test]
fn consecutive_qualitative_rows_extend_the_unlabelled_table() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    numeric_seed(&mut w, 666.0, "Glucosa");
    numeric_seed(&mut w, 648.0, "Prueba de control");
    for (y, name) in [
        (630.0, "Pesquisa Alfa"),
        (612.0, "Pesquisa Beta"),
        (594.0, "Pesquisa Gamma"),
        (576.0, "Pesquisa Delta"),
    ] {
        line(&mut w, y, &[(56.0, name), (244.0, "Negativo")]);
    }
    line(&mut w, 486.0, &[(56.0, "Constancia de pie"), (244.0, "Negativo")]);
    let ext = checked(w)?;
    let rows = ext.results();
    assert_eq!(rows.len(), 6);
    assert_eq!(
        rows[2..].iter().map(|(_, row)| row.text("name")).collect::<Vec<_>>(),
        ["Pesquisa Alfa", "Pesquisa Beta", "Pesquisa Gamma", "Pesquisa Delta"]
    );
    assert!(rows[2..].iter().all(|(_, row)| row.text("value") == "Negativo"));
    Ok(())
}

#[test]
fn range_continuation_survives_a_gap_before_its_result() -> anyhow::Result<()> {
    let mut w = report("Informe de laboratorio");
    result_header(&mut w, 688.0);
    numeric_seed(&mut w, 668.0, "Glucosa");
    numeric_seed(&mut w, 650.0, "Prueba de control");
    line(&mut w, 540.0, &[(430.0, "Rango sin resultado")]);
    numeric_seed(&mut w, 508.0, "Prueba posterior");
    line(&mut w, 497.0, &[(430.0, "Intervalo adicional")]);
    let ext = checked(w)?;
    let rows = ext.results();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].1.text("ref_range"), "70 - 100 Intervalo adicional");
    Ok(())
}

#[test]
fn a_light_page_keeps_white_labels_on_its_exposed_dark_band() -> anyhow::Result<()> {
    let mut pdf = Pdf::new();
    pdf.rect_fill(0.0, 0.0, support::pdf::PAGE_W, support::pdf::PAGE_H, (0.0, 0.0, 0.0));
    pdf.rect_fill(0.0, 0.0, support::pdf::PAGE_W, 735.0, (1.0, 1.0, 1.0));
    for (x, text) in [
        (56.0, "Prueba"),
        (244.0, "Resultado"),
        (340.0, "Unidades"),
        (430.0, "Rango de referencia"),
    ] {
        pdf.draw_string("Helvetica", 10.0, x, 757.0, text, Some((1.0, 1.0, 1.0)));
    }
    let ext = extract(&pdf.finish())?;
    let words = &ext.pdf.pages[0].words;
    assert!(
        words
            .iter()
            .any(|word| word.text == "Resultado" && word.hidden.is_none())
    );
    Ok(())
}

#[test]
fn touching_undecoded_cids_make_the_layer_unusable() {
    use ownhealth_ingest_pdf::textlayer::usable;

    let mut words: Vec<_> = "Un informe sintético de laboratorio contiene muestras de control y resultados         del ensayo realizado con el método habitual. La página permite verificar todas las columnas de la tabla."
        .split_whitespace()
        .cycle()
        .take(60)
        .map(|text| PWord::new(text, 0.0, 30.0, 10.0, 40.0))
        .collect();
    words.push(PWord::new("a(cid:3)", 0.0, 0.0, 10.0, 10.0));
    let right = words.len();
    words.push(PWord::new("(cid:4)b", 18.0, 0.0, 28.0, 10.0));
    assert!(usable(&words).0, "isolated CID glyphs");
    words[right].x0 = 10.0;
    assert!(!usable(&words).0, "adjacent CID glyphs on the same line");
    words[right].top = 12.0;
    words[right].bottom = 22.0;
    assert!(usable(&words).0, "CID glyphs on separate lines");
}

#[test]
fn adjacent_mixed_glyph_markers_in_one_word_make_the_layer_unusable() {
    use ownhealth_ingest_pdf::textlayer::usable;

    let mut words: Vec<_> = "Un informe sintético de laboratorio contiene muestras de control y resultados         del ensayo realizado con el método habitual. La página permite verificar todas las columnas de la tabla."
        .split_whitespace()
        .map(|text| PWord::new(text, 0.0, 30.0, 10.0, 40.0))
        .collect();
    let glyph_word = words.len();
    words.push(PWord::new("", 0.0, 0.0, 10.0, 10.0));
    for (text, expected) in [
        ("a(cid:3)b\u{e001}c", true),
        ("a(cid:3)\u{e001}c", false),
        ("a\u{e001}(cid:3)c", false),
    ] {
        words[glyph_word].text = text.into();
        assert_eq!(usable(&words).0, expected, "{text}");
    }
}

#[test]
fn consecutive_pua_glyphs_make_the_layer_unusable() {
    let words: Vec<_> = "Un informe sintético de laboratorio contiene muestras de control y resultados \
        del ensayo realizado con el método habitual. La página permite verificar todas las columnas de la tabla."
        .split_whitespace()
        .map(|text| PWord::new(text, 0.0, 0.0, 10.0, 10.0))
        .collect();
    let mut isolated = words;
    isolated.push(PWord::new("\u{e001}", 0.0, 0.0, 10.0, 10.0));
    assert!(ownhealth_ingest_pdf::textlayer::usable(&isolated).0);
    let mut split = isolated.clone();
    split.push(PWord::new("\u{e002}", 18.0, 0.0, 28.0, 10.0));
    assert!(ownhealth_ingest_pdf::textlayer::usable(&split).0);
    split.last_mut().expect("the second glyph added above").x0 = 10.0;
    assert!(!ownhealth_ingest_pdf::textlayer::usable(&split).0);
    isolated
        .last_mut()
        .expect("the isolated glyph added above")
        .text
        .push('\u{e002}');
    assert!(!ownhealth_ingest_pdf::textlayer::usable(&isolated).0);
}

#[test]
fn a_qualitative_strip_row_keeps_its_range_when_columns_shift() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    line(&mut w, 677.0, &[(56.0, "ORINA")]);
    line(
        &mut w,
        656.0,
        &[(56.0, "Calcio"), (411.0, "8,6"), (448.0, "mg/dL"), (500.0, "7 - 10")],
    );
    line(
        &mut w,
        638.0,
        &[
            (56.0, "Glucosa"),
            (227.0, "Negativo"),
            (411.0, "0"),
            (430.0, "-"),
            (444.0, "15"),
        ],
    );
    line(
        &mut w,
        620.0,
        &[
            (56.0, "Creatinina"),
            (411.0, "97"),
            (448.0, "mg/dL"),
            (500.0, "10 - 120"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(
        cells(&ext),
        [
            ["Calcio", "8,6", "mg/dL", "7 - 10"],
            ["Glucosa", "Negativo", "", "0 - 15"],
            ["Creatinina", "97", "mg/dL", "10 - 120"],
        ]
    );
    assert!(ext.pending_pages.is_empty());
    assert_eq!(ext.no_table_pages, Vec::<i32>::new());
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn labelled_patient_clotting_time_is_a_result() -> anyhow::Result<()> {
    let mut w = report("Informe de laboratorio");
    result_header(&mut w, 654.0);
    line(&mut w, 632.0, &[(56.0, "Paciente: Lucía Rivera")]);
    line(
        &mut w,
        608.0,
        &[(56.0, "Paciente"), (245.0, "12,7"), (340.0, "s"), (415.0, "10 - 14")],
    );
    let ext = checked(w)?;
    assert_eq!(cells(&ext), [["Paciente", "12,7", "s", "10 - 14"]]);
    Ok(())
}

#[test]
fn an_unlabelled_table_keeps_split_titres_in_the_value_column() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    for (y, name, denom) in [
        (656.0, "Anticuerpo de control", "640"),
        (638.0, "Anticuerpo auxiliar", "320"),
    ] {
        line(
            &mut w,
            y,
            &[
                (56.0, name),
                (245.0, "1"),
                (262.0, ":"),
                (272.0, denom),
                (430.0, "5 - 10"),
            ],
        );
    }
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpo de control", "1 : 640", "", "5 - 10"],
            ["Anticuerpo auxiliar", "1 : 320", "", "5 - 10"]
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

#[tokio::test]
async fn unrecognized_ordinal_pdf_values_require_review() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    result_header(&mut w, 647.0);
    let cases = [
        ("Anticuerpos anti-VHC", "ver nota"),
        ("Ac. Anti-Nucleares (Hep-2) IFA", "12/03/2025"),
        ("Anticuerpos anti-VHC", "Muestra insuficiente"),
        ("Ac. Anti-Nucleares (Hep-2) IFA", "Negativo (1/0)"),
        ("Anticuerpos anti-VHC", "Positivo débil"),
        ("Anticuerpos anti-VHC", "Indeterminado"),
        ("Anticuerpos anti-VHC", "Dudoso"),
    ];
    for (i, (name, value)) in cases.iter().enumerate() {
        line(&mut w, 629.0 - i as f64 * 18.0, &[(56.0, name), (245.0, value)]);
    }
    let pdf = w.finish().pdf;
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "ordinal-review.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.accepted, 0, "{:?}", summary.reasons);
    let ext = extract(&pdf)?;
    assert_eq!(cells(&ext), cases.map(|(name, value)| [name, value, "", ""]));
    assert_eq!(summary.reasons.get("implausible"), Some(&(cases.len() as i64)));
    assert_eq!(items(&mut c, doc, Some("candidate_row")).await?.len(), cases.len());
    assert!(obs(&mut c, doc).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn labelled_spanish_decimals_and_comparators_auto_accept() -> anyhow::Result<()> {
    let mut pdf = Pdf::new();
    let mut line = |y, cells: &[(f64, &str)]| {
        for &(x, text) in cells {
            pdf.draw_string("Vera", 10.0, x, y, text, None);
        }
    };
    line(752.0, &[(56.0, "Informe de análisis clínicos")]);
    line(
        734.0,
        &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
    );
    line(716.0, &[(56.0, "Fecha de toma: 18/06/2026")]);
    line(
        647.0,
        &[
            (56.0, "Prueba"),
            (245.0, "Resultado"),
            (340.0, "Unidades"),
            (433.0, "Referencia"),
        ],
    );
    let cases = [
        ("Creatinina", "≤ 0,9", "≤ 1,2", Some("<="), "0.9"),
        ("Bilirrubina total", "1,2", "< 1,3", None, "1.2"),
    ];
    for (i, (name, value, range, ..)) in cases.iter().enumerate() {
        line(
            629.0 - i as f64 * 18.0,
            &[(56.0, name), (245.0, value), (340.0, "mg/dL"), (433.0, range)],
        );
    }
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf.finish(), "labelled-decimals.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.accepted, 2, "{:?}", summary.reasons);
    let rows = obs(&mut c, doc).await?;
    for (name, value, range, comparator, number) in cases {
        let row = rows
            .iter()
            .find(|row| row["printed_name"] == name)
            .expect("accepted row");
        assert_eq!(row["printed_value"], value);
        assert_eq!(row["printed_ref_range"], range);
        assert_eq!(row["value_cmp"].as_str(), comparator);
        assert_eq!(row["value_num"].to_string(), number);
    }
    Ok(())
}

#[test]
fn a_page_number_banner_does_not_end_a_headed_table() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    result_header(&mut w, 666.0);
    numeric_seed(&mut w, 648.0, "Glucosa");
    line(&mut w, 630.0, &[(56.0, "Página 1 de 2")]);
    numeric_seed(&mut w, 612.0, "Prueba de control");
    line(&mut w, 594.0, &[(56.0, "Validado por")]);
    numeric_seed(&mut w, 576.0, "Código administrativo");
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext).iter().map(|row| row[0]).collect::<Vec<_>>(),
        ["Glucosa", "Prueba de control"]
    );
    Ok(())
}

#[test]
fn compact_titres_can_anchor_unlabelled_tables() -> anyhow::Result<()> {
    let mut w = report("Análisis clínicos de laboratorio");
    for (y, name, titre) in [
        (656.0, "Anticuerpo de control", "1/640"),
        (638.0, "Anticuerpo auxiliar", "1:320"),
    ] {
        line(&mut w, y, &[(56.0, name), (245.0, titre), (430.0, "5 - 10")]);
    }
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpo de control", "1/640", "", "5 - 10"],
            ["Anticuerpo auxiliar", "1:320", "", "5 - 10"],
        ]
    );
    assert_inferred(&ext);
    Ok(())
}

#[test]
fn shifted_seeds_keep_each_rows_value_unit_and_range() {
    for (result_x, range_x, unit_x) in [(242.0, 270.0, None), (224.0, 272.0, Some(252.0))] {
        let words = [
            (100.0, "Glucosa", 224.0, "86", 240.0, "70 - 100", None),
            (118.0, "Creatinina", result_x, "0,9", range_x, "0,5 - 1,2", unit_x),
        ]
        .into_iter()
        .flat_map(|(top, name, x, value, range_x, range, unit_x)| {
            [
                Some(PWord::new(name, 56.0, top, 115.0, top + 10.0)),
                Some(PWord::new(value, x, top, x + 8.0, top + 10.0)),
                unit_x.map(|x| PWord::new("mg/dL", x, top, x + 12.0, top + 10.0)),
                Some(PWord::new(range, range_x, top, range_x + 44.0, top + 10.0)),
            ]
            .into_iter()
            .flatten()
        })
        .collect();
        let page = PageModel {
            page_no: 1,
            width: 594.0,
            height: 840.0,
            text_layer_ok: true,
            words,
            flags: Default::default(),
        };
        let rows = extract_unlabelled(&page, &GENERIC, None).expect("aligned seeds");
        let values: Vec<_> = rows
            .iter()
            .map(|r| [r.text("name"), r.text("value"), r.text("unit"), r.text("ref_range")])
            .collect();
        assert_eq!(
            values,
            [
                ["Glucosa", "86", "", "70 - 100"],
                ["Creatinina", "0,9", unit_x.map_or("", |_| "mg/dL"), "0,5 - 1,2"],
            ]
        );
    }
}

#[test]
fn unit_and_range_at_the_same_column_start_keep_separate_cells() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    line(&mut w, 648.0, &[(56.0, "Glucosa"), (210.0, "86"), (245.0, "70 - 100")]);
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Creatinina"),
            (210.0, "0,9"),
            (245.0, "mg/dL"),
            (281.0, "0,5 - 1,2"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "", "70 - 100"],
            ["Creatinina", "0,9", "mg/dL", "0,5 - 1,2"]
        ]
    );
    assert_eq!(ext.no_table_pages, [1]);
    Ok(())
}

#[test]
fn shifted_units_cannot_cross_the_shared_reference_boundary() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    line(
        &mut w,
        648.0,
        &[(56.0, "Glucosa"), (210.0, "86"), (245.0, "mg/dL"), (281.0, "70 - 100")],
    );
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Creatinina"),
            (210.0, "0,9"),
            (280.0, "mg/dL"),
            (317.0, "0,5 - 1,2"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "mg/dL", "70 - 100"],
            ["Creatinina", "0,9", "mg/dL", "0,5 - 1,2"]
        ]
    );
    assert_eq!(ext.no_table_pages, [1]);
    Ok(())
}

#[test]
fn a_shared_unit_column_cannot_split_an_inline_unit() {
    let words = [
        (100.0, "Glucosa", 56.0, 103.0),
        (100.0, "86", 210.0, 221.0),
        (100.0, "mg", 223.0, 234.0),
        (100.0, "/", 239.0, 244.0),
        (100.0, "dL", 260.0, 270.0),
        (100.0, "70 - 100", 310.0, 355.0),
        (118.0, "Creatinina", 56.0, 103.0),
        (118.0, "0,9", 210.0, 224.0),
        (118.0, "mg/dL", 260.0, 285.0),
        (118.0, "0,5 - 1,2", 310.0, 355.0),
    ]
    .into_iter()
    .map(|(top, text, left, right)| PWord::new(text, left, top, right, top + 10.0))
    .collect();
    let page = PageModel {
        page_no: 1,
        width: 595.0,
        height: 842.0,
        text_layer_ok: true,
        words,
        flags: Default::default(),
    };
    let rows = extract_unlabelled(&page, &GENERIC, None).expect("the two seed rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text("unit"), "mg / dL");
    assert_eq!(rows[1].text("unit"), "mg/dL");
}

#[tokio::test]
async fn uncertain_pending_tests_wait_for_page_review() -> anyhow::Result<()> {
    for labelled in [false, true] {
        let mut w = report("Informe de análisis clínicos");
        if labelled {
            line(
                &mut w,
                665.0,
                &[
                    (56.0, "Prueba"),
                    (210.0, "Resultado"),
                    (260.0, "Unidades"),
                    (310.0, "Referencia"),
                ],
            );
        }
        line(
            &mut w,
            648.0,
            &[(56.0, "Glucosa"), (210.0, "86"), (260.0, "mg/dL"), (310.0, "70 - 100")],
        );
        line(
            &mut w,
            630.0,
            &[
                (56.0, "Creatinina"),
                (210.0, "0,9"),
                (260.0, "mg/dL"),
                (310.0, "0,5 - 1,2"),
            ],
        );
        line(&mut w, 612.0, &[(56.0, "Ferritina"), (210.0, "Pendiente")]);
        let pdf = w.finish().pdf;
        let ext = extract(&pdf)?;
        assert_eq!(ext.pending().len(), 1);
        assert_eq!(ext.no_table_pages, if labelled { vec![] } else { vec![1] });
        let e = env().await?;
        let mut c = e.conn().await?;
        let doc = e.store_pdf(&mut c, &pdf, "inferred-pending.pdf").await?;
        sqlx::query(
            "insert into expected_test (report_document_id, printed_name, reason) values ($1, 'Old', 'Pendiente')",
        )
        .bind(doc)
        .execute(&mut *c)
        .await?;
        let summary = import_pdf_opts(
            &mut c,
            &e.blobs,
            doc,
            false,
            ImportOptions {
                threshold: if labelled { 0.99 } else { DEFAULT_THRESHOLD },
                ocr: false,
            },
        )
        .await?;
        let expected: i64 = sqlx::query_scalar("select count(*) from expected_test where report_document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(expected, 0);
        assert_eq!(summary.reasons.get("pending_document"), Some(&1));
    }
    Ok(())
}

#[tokio::test]
async fn overlapping_inferred_columns_send_the_page_to_review() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    line(&mut w, 648.0, &[(56.0, "Glucosa"), (224.0, "86"), (246.0, "70 - 100")]);
    line(&mut w, 630.0, &[(56.0, "Anti-VHC"), (244.0, "Negativo")]);
    line(
        &mut w,
        612.0,
        &[(56.0, "Creatinina"), (242.0, "0,9"), (270.0, "0,5 - 1,2")],
    );
    let pdf = w.finish().pdf;
    let ext = extract(&pdf)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "", "70 - 100"],
            ["Anti-VHC", "Negativo", "", ""],
            ["Creatinina", "0,9", "", "0,5 - 1,2"],
        ]
    );
    assert_eq!(ext.no_table_pages, [1]);
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "overlapping-columns.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("pending_document"), Some(&1));
    let pages = items(&mut c, doc, Some("pending_document")).await?;
    assert_eq!(pages.len(), 1);
    ownhealth_core::review::dismiss(&mut c, uuid(&pages[0]["id"]), e.fam.user("alex"), None).await?;
    assert_eq!(summary.accepted, 0);
    assert!(obs(&mut c, doc).await?.is_empty());
    let mut queued: Vec<_> = items(&mut c, doc, Some("candidate_row"))
        .await?
        .into_iter()
        .map(|item| {
            assert_eq!(item["status"], "open");
            item["payload"]["observation"]["printed_name"]
                .as_str()
                .expect("the candidate has a printed analyte name")
                .to_string()
        })
        .collect();
    queued.sort();
    assert_eq!(queued, ["Anti-VHC", "Creatinina", "Glucosa"]);
    Ok(())
}

fn two_cover_pages() -> Writer {
    let mut w = Writer::new();
    for _ in 0..2 {
        line(
            &mut w,
            750.0,
            &[(56.0, "Administrative cover sheet. Reception issued this copy.")],
        );
        line(
            &mut w,
            732.0,
            &[(
                56.0,
                "Please keep this copy with your own records. Filing details are inside.",
            )],
        );
        line(
            &mut w,
            714.0,
            &[(
                56.0,
                "Office hours are Monday through Friday. Send general enquiries to reception.",
            )],
        );
        w.new_page();
    }
    w
}

#[tokio::test]
async fn a_later_inferred_table_with_no_usable_rows_still_goes_to_review() -> anyhow::Result<()> {
    let mut w = two_cover_pages();
    spanish_lab_heading(&mut w);
    // The numeric columns overlap across these two lines, but both are notes.
    line(&mut w, 648.0, &[(56.0, "Nota: A"), (224.0, "86"), (246.0, "70 - 100")]);
    line(
        &mut w,
        630.0,
        &[(56.0, "Nota: B"), (242.0, "0,9"), (270.0, "0,5 - 1,2")],
    );
    let pdf = w.finish().pdf;
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "cover-then-overlap.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(summary.accepted, 0);
    let queue = items(&mut c, doc, Some("pending_document")).await?;
    assert_eq!(queue.len(), 1, "{summary:?}");
    assert!(
        queue[0]["payload"]["pages"]
            .as_array()
            .expect("pending document review should list page numbers")
            .contains(&serde_json::json!(3))
    );
    Ok(())
}

#[tokio::test]
async fn a_later_strip_only_page_goes_to_review() -> anyhow::Result<()> {
    let mut w = two_cover_pages();
    spanish_lab_heading(&mut w);
    line(&mut w, 674.0, &[(56.0, "Análisis de orina")]);
    line(
        &mut w,
        648.0,
        &[(56.0, "Glucosa"), (245.0, "Negativo"), (430.0, "0 - 15")],
    );
    let pdf = w.finish().pdf;

    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "cover-then-strip.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(summary.accepted, 0);
    let queue = items(&mut c, doc, Some("pending_document")).await?;
    assert_eq!(queue.len(), 1, "{summary:?}");
    assert!(
        queue[0]["payload"]["pages"]
            .as_array()
            .expect("pending document review should list page numbers")
            .contains(&serde_json::json!(3))
    );
    assert_eq!(extract(&pdf)?.cls.doc_type, "lab_report");
    Ok(())
}

#[test]
fn skipped_rows_between_aligned_seeds_send_the_page_to_review() -> anyhow::Result<()> {
    let name = "Anti-VHC";
    let close_value = 56.0 + text_width(name, Font::Regular, 10.0) + 3.0;
    for (name_x, value_x) in [(56.0, close_value), (110.0, 244.0)] {
        let mut w = report("Informe de análisis clínicos");
        for (y, seed) in [(648.0, "TSH"), (612.0, "TSH")] {
            line(
                &mut w,
                y,
                &[(56.0, seed), (value_x, "86"), (340.0, "mg/dL"), (430.0, "70 - 100")],
            );
        }
        line(&mut w, 630.0, &[(name_x, name), (value_x, "Negativo")]);
        let ext = extract(&w.finish().pdf)?;
        assert_eq!(cells(&ext), [["TSH", "86", "mg/dL", "70 - 100"]; 2]);
        assert_eq!(ext.no_table_pages, [1], "name at {name_x}, value at {value_x}");
    }
    Ok(())
}

#[test]
fn a_result_line_with_a_previous_result_date_sends_the_page_to_review() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    for y in [648.0, 612.0] {
        line(
            &mut w,
            y,
            &[(56.0, "TSH"), (244.0, "86"), (340.0, "mg/dL"), (430.0, "70 - 100")],
        );
    }
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Ferritina"),
            (244.0, "45"),
            (340.0, "ng/mL"),
            (430.0, "30 - 400"),
            (500.0, "12/01/2026"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(cells(&ext), [["TSH", "86", "mg/dL", "70 - 100"]; 2]);
    assert_eq!(ext.no_table_pages, [1]);
    Ok(())
}

#[test]
fn unlabelled_results_with_dates_just_outside_the_seed_span_send_pages_to_review() -> anyhow::Result<()> {
    for date_row_y in [666.0, 612.0] {
        let mut w = report("Informe de análisis clínicos");
        numeric_seed(&mut w, 648.0, "Glucosa");
        numeric_seed(&mut w, 630.0, "Sodio");
        line(
            &mut w,
            date_row_y,
            &[
                (56.0, "Ferritina"),
                (244.0, "45"),
                (340.0, "ng/mL"),
                (430.0, "30 - 400"),
                (500.0, "12/01/2026"),
            ],
        );
        let ext = extract(&w.finish().pdf)?;
        assert_eq!(ext.results().len(), 2);
        assert_eq!(ext.no_table_pages, [1], "skipped result at {date_row_y}");
    }
    Ok(())
}

#[test]
fn a_result_and_date_in_the_same_value_cell_send_the_page_to_review() -> anyhow::Result<()> {
    for stray_date in ["12/01/2026", "12 / 01 / 2026"] {
        for (name, result) in [
            ("Ferritina", Some("45")),
            ("Ac. Anti-Nucleares (Hep-2) IFA", Some("Negativo")),
            ("Impresión", None),
        ] {
            let mut w = report("Informe de análisis clínicos");
            line(&mut w, 666.0, &[(56.0, "Prueba"), (245.0, "Resultado")]);
            line(&mut w, 648.0, &[(56.0, "Sodio"), (245.0, "141")]);
            let row = if let Some(result) = result {
                vec![(56.0, name), (245.0, result), (415.0, stray_date)]
            } else {
                vec![(56.0, name), (245.0, stray_date)]
            };
            line(&mut w, 630.0, &row);
            let ext = extract(&w.finish().pdf)?;
            assert_eq!(cells(&ext), [["Sodio", "141", "", ""]]);
            let expected: &[i32] = if result.is_some() { &[1] } else { &[] };
            assert_eq!(ext.no_table_pages, expected);
        }
    }
    Ok(())
}

#[test]
fn a_headed_result_with_an_unassigned_historical_date_sends_the_page_to_review() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    result_header(&mut w, 666.0);
    line(
        &mut w,
        648.0,
        &[(56.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (415.0, "70 - 100")],
    );
    line(&mut w, 630.0, &[(245.0, "12/01/2026")]);
    line(
        &mut w,
        612.0,
        &[
            (56.0, "Ferritina"),
            (245.0, "45"),
            (340.0, "ng/mL"),
            (415.0, "30 - 400"),
            (500.0, "12/01/2026"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(cells(&ext), [["Glucosa", "86", "mg/dL", "70 - 100"]]);
    assert!(ext.pending_pages.is_empty());
    assert_eq!(ext.no_table_pages, [1], "page with a skipped result must go to review");
    Ok(())
}

#[test]
fn an_unlabelled_table_keeps_a_name_suffix_out_of_the_result() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    let name = "Anticuerpo de control";
    let name_x = 231.0 - text_width(name, Font::Regular, 10.0);
    line(
        &mut w,
        648.0,
        &[
            (name_x, "Glucosa"),
            (244.0, "86"),
            (340.0, "mg/dL"),
            (430.0, "70 - 100"),
        ],
    );
    line(
        &mut w,
        630.0,
        &[
            (name_x, name),
            (239.0, "12"),
            (264.0, "4,1"),
            (340.0, "mg/dL"),
            (430.0, "3 - 8"),
        ],
    );
    line(
        &mut w,
        612.0,
        &[
            (name_x, "Ácido úrico"),
            (264.0, "4,2"),
            (340.0, "mg/dL"),
            (430.0, "3 - 8"),
        ],
    );
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "86", "mg/dL", "70 - 100"],
            ["Anticuerpo de control 12", "4,1", "mg/dL", "3 - 8"],
            ["Ácido úrico", "4,2", "mg/dL", "3 - 8"],
        ]
    );
    assert!(ext.no_table_pages.is_empty());
    Ok(())
}

#[test]
fn a_later_unreadable_spanish_table_preserves_earlier_english_results() -> anyhow::Result<()> {
    let mut w = two_cover_pages_with_english_results();
    spanish_lab_heading(&mut w);
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert_eq!(ext.no_table_pages, [3]);
    assert_eq!(cells(&ext), [["Glucose", "1,250", "mg/dL", "70 - 100"]; 2]);
    assert_eq!(ext.locale(), "en");
    Ok(())
}

#[test]
fn a_weak_spanish_lab_page_establishes_the_locale_after_cover_pages_without_rows() -> anyhow::Result<()> {
    let mut w = Writer::new();
    for _ in 0..2 {
        line(
            &mut w,
            750.0,
            &[(56.0, "Administrative cover sheet. Keep the copy for your records.")],
        );
        w.new_page();
    }
    line(&mut w, 752.0, &[(56.0, "Laboratorio de control")]);
    line(
        &mut w,
        734.0,
        &[(
            56.0,
            "Mediciones rutinarias. Instrumentos calibrados. Procesamiento automatizado.",
        )],
    );
    line(
        &mut w,
        716.0,
        &[(
            56.0,
            "Concentraciones verificadas mediante controles internos adicionales.",
        )],
    );
    for (y, name, value) in [(648.0, "Glucosa", "1,250"), (630.0, "Ferritina", "45")] {
        line(
            &mut w,
            y,
            &[(56.0, name), (244.0, value), (340.0, "mg/dL"), (430.0, "70 - 100")],
        );
    }
    let ext = extract(&w.finish().pdf)?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert_eq!(ext.results().len(), 2);
    assert_eq!(ext.locale(), "es");
    let page = ext.pages.iter().find(|p| !p.rows.is_empty()).expect("the lab table");
    let check = page
        .separator_check(&page.rows[0], ext.locale())
        .expect("weak language leaves the separator in review");
    assert_eq!(check.reason.as_deref(), Some("ambiguous_separator"));
    Ok(())
}

fn two_cover_pages_with_english_results() -> Writer {
    let mut w = Writer::new();
    for _ in 0..2 {
        line(
            &mut w,
            750.0,
            &[(56.0, "Administrative cover sheet. Reception issued this copy.")],
        );
        line(
            &mut w,
            732.0,
            &[(
                56.0,
                "Please keep this copy with your own records. Filing details are inside.",
            )],
        );
        line(
            &mut w,
            714.0,
            &[(
                56.0,
                "Office hours are Monday through Friday. Send general enquiries to reception.",
            )],
        );
        line(
            &mut w,
            666.0,
            &[
                (56.0, "Test"),
                (245.0, "Result"),
                (340.0, "Units"),
                (430.0, "Ref. range"),
            ],
        );
        line(
            &mut w,
            648.0,
            &[
                (56.0, "Glucose"),
                (245.0, "1,250"),
                (340.0, "mg/dL"),
                (430.0, "70 - 100"),
            ],
        );
        w.new_page();
    }
    w
}

fn english_lab_pages(count: usize) -> Writer {
    let mut w = Writer::new();
    for (name, value) in [("Glucose", "86.5"), ("Uric acid", "4.2")].into_iter().take(count) {
        line(
            &mut w,
            752.0,
            &[(56.0, "Laboratory report and reference ranges for the collected sample")],
        );
        line(
            &mut w,
            734.0,
            &[(56.0, "Patient: Alex Rivera   Date of birth: 1979-05-14")],
        );
        line(&mut w, 716.0, &[(56.0, "Collected: 2026-06-18")]);
        line(
            &mut w,
            666.0,
            &[
                (56.0, "Test"),
                (245.0, "Result"),
                (340.0, "Units"),
                (430.0, "Reference range"),
            ],
        );
        let range = if name == "Glucose" { "70 - 100" } else { "3 - 8" };
        line(
            &mut w,
            648.0,
            &[(56.0, name), (245.0, value), (340.0, "mg/dL"), (430.0, range)],
        );
        w.new_page();
    }
    w
}

fn spanish_lab_heading(w: &mut Writer) {
    line(w, 752.0, &[(56.0, "Informe de laboratorio y análisis clínicos")]);
    line(
        w,
        734.0,
        &[(
            56.0,
            "Muestra de control para verificar las unidades y los valores de referencia",
        )],
    );
    line(
        w,
        714.0,
        &[(
            56.0,
            "Las determinaciones del análisis se indican en la tabla de resultados",
        )],
    );
}

#[tokio::test]
async fn labelled_spanish_page_uses_its_own_decimal_separator() -> anyhow::Result<()> {
    let mut w = english_lab_pages(2);
    spanish_lab_heading(&mut w);
    result_header(&mut w, 666.0);
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Creatinina"),
            (245.0, "1,250"),
            (340.0, "mg/dL"),
            (430.0, "< 1,4"),
        ],
    );
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Sodio"),
            (245.0, "141"),
            (340.0, "mmol/L"),
            (430.0, "135 - 145,500"),
        ],
    );
    line(
        &mut w,
        612.0,
        &[
            (56.0, "Potasio"),
            (245.0, "4,25"),
            (340.0, "mmol/L"),
            (430.0, "3,5 - 5,1"),
        ],
    );
    let pdf = w.finish().pdf;
    let ext = extract(&pdf)?;
    assert_eq!(ext.locale(), "en");
    assert_eq!(ext.results().len(), 5);
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "mixed-labelled.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("ambiguous_separator"), Some(&2));
    let accepted = obs(&mut c, doc).await?;
    let potassium = accepted
        .iter()
        .find(|row| row["printed_name"] == "Potasio")
        .expect("unambiguous potassium row accepted");
    assert_eq!(potassium["value_num"].to_string(), "4.25");
    assert!(
        obs(&mut c, doc)
            .await?
            .iter()
            .all(|row| row["printed_name"] != "Creatinina")
    );
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    let creatinine = queued
        .iter()
        .find(|item| item["payload"]["observation"]["printed_name"] == "Creatinina")
        .expect("the mixed-locale result waits in review");
    assert_eq!(creatinine["reasons"], serde_json::json!(["ambiguous_separator"]));
    let sodium = queued
        .iter()
        .find(|item| item["payload"]["observation"]["printed_name"] == "Sodio")
        .expect("the ambiguous reference bound waits in review");
    assert_eq!(sodium["reasons"], serde_json::json!(["ambiguous_separator"]));
    accept(&mut c, uuid(&creatinine["id"]), e.fam.user("alex"), None).await?;
    let rows = obs(&mut c, doc).await?;
    let row = rows
        .iter()
        .find(|row| row["printed_name"] == "Creatinina")
        .expect("creatinine row accepted after review");
    assert_eq!(
        Decimal::from_str_exact(&row["value_num"].to_string())?,
        Decimal::new(125, 2)
    );
    Ok(())
}

#[tokio::test]
async fn tied_english_table_uses_the_report_locale_for_its_review_candidate() -> anyhow::Result<()> {
    let mut w = english_lab_pages(1);
    // Enough text for a usable layer, without changing the header and footer's 2–2 language score.
    line(
        &mut w,
        752.0,
        &[(
            56.0,
            "Analytical measurements appear below. Numeric concentrations originate from calibrated instruments.",
        )],
    );
    line(
        &mut w,
        734.0,
        &[(56.0, "Instrument calibration passed internal quality checks.")],
    );
    line(
        &mut w,
        666.0,
        &[
            (56.0, "Analyte"),
            (245.0, "Result"),
            (340.0, "Unit"),
            (430.0, "Ref. range"),
        ],
    );
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Ferritin"),
            (245.0, "1,250"),
            (340.0, "ng/mL"),
            (430.0, "30 - 400"),
        ],
    );
    line(&mut w, 100.0, &[(56.0, "Laboratorio de la Costa")]);
    let pdf = w.finish().pdf;
    let ext = extract(&pdf)?;
    assert_eq!(ext.locale(), "en");
    assert_eq!(ext.results().len(), 2);
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "english-with-spanish-footer.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("ambiguous_separator"), Some(&1));
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    let ferritin = queued
        .iter()
        .find(|item| item["payload"]["observation"]["printed_name"] == "Ferritin")
        .expect("the tied page sends Ferritin to review");
    let preview = ownhealth_core::observations::ObservationIn::from_json(ferritin["payload"]["observation"].clone())?;
    assert_eq!(preview.value_num, Some(Decimal::new(1250, 0)));
    assert!(
        obs(&mut c, doc)
            .await?
            .iter()
            .all(|row| row["printed_name"] != "Ferritin")
    );
    Ok(())
}

#[tokio::test]
async fn recovered_spanish_rows_use_their_locale_after_english_lab_pages() -> anyhow::Result<()> {
    let mut w = english_lab_pages(2);
    spanish_lab_heading(&mut w);
    line(
        &mut w,
        648.0,
        &[(56.0, "Fósforo"), (245.0, "1.234"), (340.0, "mg/dL"), (430.0, "< 5")],
    );
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Bilirrubina total"),
            (245.0, "1,2"),
            (340.0, "mg/dL"),
            (430.0, "< 1,3"),
        ],
    );
    let pdf = w.finish().pdf;
    let ext = extract(&pdf)?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert_eq!(ext.locale(), "en");
    assert_eq!(
        ext.results().len(),
        4,
        "{:?}, unread {:?}, no table {:?}",
        cells(&ext),
        ext.pending_pages,
        ext.no_table_pages,
    );
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "mixed-language.pdf").await?;
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("ambiguous_separator"), Some(&1));
    let english = obs(&mut c, doc).await?;
    assert_eq!(english.len(), 2, "{:?}", summary.reasons);
    for (name, value) in [("Glucose", "86.5"), ("Uric acid", "4.2")] {
        let row = english
            .iter()
            .find(|row| row["printed_name"] == name)
            .expect("accepted English row");
        assert_eq!(row["value_num"].to_string(), value);
    }
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(queued.len(), 2);
    for item in queued {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }
    let rows = obs(&mut c, doc).await?;
    let phosphorus = rows
        .iter()
        .find(|row| row["printed_name"] == "Fósforo")
        .expect("confirmed phosphorus row");
    assert_eq!(phosphorus["value_num"].to_string(), "1.234");
    let spanish = rows
        .iter()
        .find(|row| row["printed_name"] == "Bilirrubina total")
        .expect("confirmed Spanish row");
    assert_eq!(spanish["value_num"].to_string(), "1.2");
    assert_eq!(spanish["ref_high"].to_string(), "1.3");
    Ok(())
}

async fn assert_mixed_page_separator_review(footer: &str) -> anyhow::Result<()> {
    let mut w = Writer::new();
    line(&mut w, 750.0, &[(56.0, "Laboratorio de la Costa")]);
    line(
        &mut w,
        732.0,
        &[(56.0, "Patient: Alex Rivera  Date of birth: 1979-05-14")],
    );
    line(&mut w, 714.0, &[(56.0, "Collected: 2026-06-18")]);
    line(
        &mut w,
        666.0,
        &[
            (56.0, "Analyte"),
            (245.0, "Result"),
            (340.0, "Unit"),
            (430.0, "Ref. range"),
        ],
    );
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Ferritin"),
            (245.0, "1,250"),
            (340.0, "ng/mL"),
            (430.0, "30 - 400"),
        ],
    );
    line(&mut w, 100.0, &[(56.0, footer)]);
    line(&mut w, 82.0, &[(56.0, "Consultas externas. Recepción central.")]);
    let pdf = w.finish().pdf;
    let ext = extract(&pdf)?;
    assert!(ext.template.is_none());
    assert_eq!(ext.locale(), "es");
    assert_eq!(
        ext.results().len(),
        1,
        "{:?}",
        ext.pdf.pages[0]
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
    );
    assert!(ext.cls.collected_at.is_some());
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "mixed-ferritin.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(summary.accepted, 0, "{summary:?}");
    assert_eq!(summary.reasons.get("ambiguous_separator"), Some(&1), "{summary:?}");
    let review = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(review.len(), 1);
    assert_eq!(review[0]["payload"]["observation"]["printed_name"], "Ferritin");
    assert!(obs(&mut c, doc).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn tied_page_language_does_not_resolve_a_grouped_number() -> anyhow::Result<()> {
    assert_mixed_page_separator_review("Calle de la Paz y del Mar").await
}

#[tokio::test]
async fn one_word_language_margin_does_not_resolve_a_grouped_number() -> anyhow::Result<()> {
    assert_mixed_page_separator_review("Calle de la Paz y del Mar. Planta de acceso").await
}

#[tokio::test]
async fn contradictory_ana_pattern_pairs_are_queued() -> anyhow::Result<()> {
    let mut w = report("Informe de análisis clínicos");
    result_header(&mut w, 666.0);
    let cases = [
        "Patrón homogéneo (AC-0)",
        "Moteado (AC-0)",
        "AC-0 (patrón moteado)",
        "Patrón moteado (homogéneo)",
    ];
    for (i, value) in cases.iter().enumerate() {
        line(
            &mut w,
            648.0 - i as f64 * 18.0,
            &[
                (56.0, "Ac. Anti-Nucleares (Hep-2) IFA"),
                (245.0, value),
                (430.0, "Negativo"),
            ],
        );
    }
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &w.finish().pdf, "ana-patterns.pdf").await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    let queued = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(summary.reasons.get("flag_mismatch"), Some(&4), "{summary:?}");
    assert_eq!(queued.len(), 4);
    assert!(obs(&mut c, doc).await?.is_empty());
    Ok(())
}

// ------------------------------------------------- limits written in words ----

/// The words of one printed line, each text with its left edge.
type Line<'a> = &'a [(f64, &'a str)];

const LIMIT_COLUMNS: Line<'static> = &[
    (56.0, "Prueba"),
    (245.0, "Resultado"),
    (400.0, "Unidades"),
    (460.0, "Referencia"),
];
const LIMIT_FLAG_COLUMNS: Line<'static> = &[
    (56.0, "Prueba"),
    (200.0, "Marca"),
    (245.0, "Resultado"),
    (400.0, "Unidades"),
    (460.0, "Referencia"),
];

/// The name, flag and value of each row below `header`, and whether its confidence lets it be stored
/// without a person. Each line has its own height on the page.
fn limit_rows(header: Line<'_>, lines: &[(f64, Line<'_>)]) -> anyhow::Result<Vec<([String; 3], bool)>> {
    let mut w = report("Informe de análisis clínicos");
    line(&mut w, 647.0, header);
    for &(y, cells) in lines {
        line(&mut w, y, cells);
    }
    Ok(checked(w)?
        .results()
        .into_iter()
        .map(|(spec, row)| {
            let cells = ["name", "flag", "value"].map(|kind| row.text(kind).to_string());
            (cells, row.conf(spec.prior) >= MIN_THRESHOLD)
        })
        .collect())
}

/// The rows of lines placed at their distance from the top of the page, each line 10 high.
fn placed_rows(lines: &[(f64, Line<'_>)]) -> Vec<Row> {
    let mut words = Vec::new();
    for &(top, cells) in lines {
        for &(start, text) in cells {
            let mut x = start;
            for word in text.split(' ') {
                let end = x + 5.0 * word.chars().count() as f64;
                words.push(PWord::new(word, x, top, end, top + 10.0));
                x = end + 5.0;
            }
        }
    }
    let page = PageModel {
        page_no: 1,
        width: 594.0,
        height: 840.0,
        text_layer_ok: true,
        words,
        flags: Default::default(),
    };
    extract_page(&page, &GENERIC).rows
}

/// The same for one printed row.
fn limit_row(header: Line<'_>, row: Line<'_>) -> anyhow::Result<([String; 3], bool)> {
    let mut rows = limit_rows(header, &[(629.0, row)])?;
    assert_eq!(rows.len(), 1, "{row:?}");
    Ok(rows.remove(0))
}

/// A limit in words stays in the result cell and waits for a person. Before, "Inferior a 0,5" was the
/// result "0,5" of a test named "Creatinina Inferior a".
#[test]
fn a_limit_in_words_stays_with_its_number_and_waits() -> anyhow::Result<()> {
    for value in [
        "Inferior a 0,5",
        "INFERIOR A 0,5",
        "Menor o igual a 0,5",
        "Superior a 90",
        "Less than 0.5",
        "Less than or equal to 0.5",
        "Inferior a 1/80",
        "No superior a 5",
        "Not less than 5",
        "Non inférieur à 5",
    ] {
        let row = [(56.0, "Creatinina"), (245.0, value), (400.0, "mg/dL"), (460.0, "< 5")];
        let (cells, stored) = limit_row(LIMIT_COLUMNS, &row)?;
        assert_eq!(cells, ["Creatinina", "", value]);
        assert!(!stored, "{value}");
    }
    Ok(())
}

/// The words of a limit in the column beside the result make the row wait. They stay where they are.
#[test]
fn a_limit_beside_the_result_waits() -> anyhow::Result<()> {
    let remarks_after: Line<'_> = &[
        (56.0, "Prueba"),
        (200.0, "Resultado"),
        (267.0, "Estado"),
        (340.0, "Unidades"),
        (433.0, "Referencia"),
    ];
    let flag_after: Line<'_> = &[
        (56.0, "Prueba"),
        (200.0, "Resultado"),
        (267.0, "Marca"),
        (340.0, "Unidades"),
        (433.0, "Referencia"),
    ];
    let name = (56.0, "Creatinina");
    for words in ["Inferior a", "Less than"] {
        let row = [name, (196.0, words), (252.0, "0,9"), (400.0, "mg/dL"), (460.0, "< 5")];
        let (cells, stored) = limit_row(LIMIT_FLAG_COLUMNS, &row)?;
        assert_eq!(cells, ["Creatinina", words, "0,9"]);
        assert!(!stored, "{words}");
    }
    for words in ["o menos", "o más", "or less"] {
        let row = [name, (245.0, "0,9"), (262.0, words), (340.0, "mg/dL"), (433.0, "< 1,2")];
        for (header, flag) in [(remarks_after, ""), (flag_after, words)] {
            let (cells, stored) = limit_row(header, &row)?;
            assert_eq!(cells, ["Creatinina", flag, "0,9"]);
            assert!(!stored, "{words}");
        }
    }
    Ok(())
}

/// The capital and the small ß are read as ss, in the result cell and beside it.
#[test]
fn a_german_limit_with_an_eszett_waits() -> anyhow::Result<()> {
    let header: Line<'_> = &[
        (56.0, "Untersuchung"),
        (150.0, "Kennz."),
        (260.0, "Ergebnis"),
        (400.0, "Einheit"),
        (460.0, "Referenzbereich"),
    ];
    let name = (56.0, "Kreatinin");
    let rest = [(400.0, "mg/dL"), (460.0, "< 100")];
    let (cells, stored) = limit_row(header, &[&[name, (260.0, "90")][..], &rest].concat())?;
    assert_eq!(cells, ["Kreatinin", "", "90"]);
    assert!(stored);
    for words in ["Größer als", "Größer oder gleich", "Nicht größer als"] {
        let value = format!("{words} 90");
        let (cells, stored) = limit_row(header, &[&[name, (260.0, value.as_str())][..], &rest].concat())?;
        assert_eq!(cells, ["Kreatinin", "", value.as_str()]);
        assert!(!stored, "{value}");
        let (cells, stored) = limit_row(header, &[&[name, (150.0, words), (260.0, "90")][..], &rest].concat())?;
        assert_eq!(cells, ["Kreatinin", words, "90"]);
        assert!(!stored, "{words}");
    }
    // the test fonts have no capital ß, so its words are placed directly
    let row: Line<'_> = &[
        (56.0, "Kreatinin"),
        (150.0, "GRÖẞER ALS"),
        (260.0, "90"),
        (400.0, "mg/dL"),
    ];
    let rows = placed_rows(&[(100.0, header), (120.0, row)]);
    let read: Vec<_> = rows.iter().map(|row| [row.text("flag"), row.text("value")]).collect();
    assert_eq!(read, [["GRÖẞER ALS", "90"]]);
    assert!(rows[0].conf(GENERIC.prior) < MIN_THRESHOLD);
    Ok(())
}

/// Punctuation around the words of a limit does not hide them.
#[test]
fn a_limit_with_punctuation_waits() -> anyhow::Result<()> {
    let name = (56.0, "Creatinina");
    let rest = [(400.0, "mg/dL"), (460.0, "< 5")];
    for value in ["Inferior a: 5", "(Inferior a) 5"] {
        let (cells, stored) = limit_row(LIMIT_COLUMNS, &[&[name, (245.0, value)][..], &rest].concat())?;
        assert_eq!(cells, ["Creatinina", "", value]);
        assert!(!stored, "{value}");
    }
    for words in ["Inferior a:", "(Inferior a)"] {
        let row = [&[name, (195.0, words), (252.0, "5")][..], &rest].concat();
        let (cells, stored) = limit_row(LIMIT_FLAG_COLUMNS, &row)?;
        assert_eq!(cells, ["Creatinina", words, "5"]);
        assert!(!stored, "{words}");
    }
    let remarks: Line<'_> = &[
        (56.0, "Prueba"),
        (200.0, "Resultado"),
        (267.0, "Estado"),
        (400.0, "Unidades"),
        (460.0, "Referencia"),
    ];
    for (remark, waits) in [("(o menos)", true), ("(validado)", false)] {
        let row = [&[name, (200.0, "5"), (267.0, remark)][..], &rest].concat();
        let (cells, stored) = limit_row(remarks, &row)?;
        assert_eq!(cells, ["Creatinina", "", "5"]);
        assert_eq!(stored, !waits, "{remark}");
    }
    Ok(())
}

/// The words of a limit after the number, in the unit column or in a table without one.
#[test]
fn a_limit_in_the_unit_waits() -> anyhow::Result<()> {
    let no_unit: Line<'_> = &[(56.0, "Prueba"), (245.0, "Resultado"), (460.0, "Referencia")];
    let name = (56.0, "Creatinina");
    let range = (480.0, "< 1,2");
    for (unit, waits) in [
        ("mg/dL", false),
        ("o menos", true),
        ("mg/dL o menos", true),
        ("(o más)", true),
    ] {
        let printed = format!("0,5 {unit}");
        for (header, row) in [
            (LIMIT_COLUMNS, vec![name, (245.0, "0,5"), (400.0, unit), range]),
            (no_unit, vec![name, (245.0, printed.as_str()), range]),
        ] {
            let (cells, stored) = limit_row(header, &row)?;
            assert_eq!(cells, ["Creatinina", "", "0,5"]);
            assert_eq!(stored, !waits, "{row:?}");
        }
    }
    Ok(())
}

/// A limit on a line of its own can belong to the result above or below it, so both wait. The number is
/// left as printed. The words get their own row, so a person sees them, unless they stand alone in the name column.
#[test]
fn a_limit_on_its_own_line_holds_the_results_beside_it() -> anyhow::Result<()> {
    fn result<'a>(name: &'a str, value: &'a str) -> [(f64, &'a str); 4] {
        [(56.0, name), (245.0, value), (400.0, "mg/dL"), (460.0, "< 500")]
    }
    let [glucose, urea, creatinine, calcium] = [
        result("Glucosa", "86"),
        result("Urea", "30"),
        result("Creatinina", "5"),
        result("Calcio", "9"),
    ];
    // the second set of heights puts the limit after a wide gap, where only clean results are read
    for heights in [[629.0, 611.0, 593.0, 575.0, 557.0], [629.0, 611.0, 499.0, 481.0, 463.0]] {
        // the flag and the value of the row with the words
        for (x, words, own_row) in [
            (245.0, "Inferior a", Some(("", "Inferior a"))),
            (245.0, "No superior a", Some(("", "No superior a"))),
            (245.0, "(o menos)", Some(("", "(o menos)"))),
            (195.0, "Less than", Some(("Less than", ""))),
            (56.0, "Inferior a:", None),
        ] {
            let limit = [(x, words)];
            let lines: [Line<'_>; 5] = [&glucose, &urea, &limit, &creatinine, &calcium];
            let lines: Vec<_> = heights.into_iter().zip(lines).collect();
            let rows = limit_rows(LIMIT_FLAG_COLUMNS, &lines)?;
            let read: Vec<_> = rows
                .iter()
                .map(|(cells, stored)| (cells[0].as_str(), cells[1].as_str(), cells[2].as_str(), *stored))
                .collect();
            let mut expected = vec![("Glucosa", "", "86", true), ("Urea", "", "30", false)];
            expected.extend(own_row.map(|(flag, value)| ("", flag, value, false)));
            expected.extend([("Creatinina", "", "5", false), ("Calcio", "", "9", true)]);
            assert_eq!(read, expected, "{words} at {x}, {heights:?}");
        }
    }
    // a unit or a range printed on the line stays in the row with the words
    let cases: [(Line<'_>, [&str; 5]); 4] = [
        (
            &[(245.0, "Inferior a"), (400.0, "mg/dL"), (460.0, "< 5")],
            ["", "", "Inferior a", "mg/dL", "< 5"],
        ),
        (
            &[(195.0, "Less than"), (400.0, "mg/dL"), (460.0, "< 5")],
            ["", "Less than", "", "mg/dL", "< 5"],
        ),
        (&[(400.0, "o menos"), (460.0, "< 5")], ["", "", "", "o menos", "< 5"]),
        (
            &[(56.0, "Inferior a"), (460.0, "< 5")],
            ["Inferior a", "", "", "", "< 5"],
        ),
    ];
    for (limit, printed) in cases {
        let rows = placed_rows(&[
            (100.0, LIMIT_FLAG_COLUMNS),
            (120.0, &urea),
            (140.0, limit),
            (160.0, &creatinine),
        ]);
        let read: Vec<_> = rows
            .iter()
            .map(|row| {
                let cells = ["name", "flag", "value", "unit", "ref_range"].map(|kind| row.text(kind));
                (cells, row.conf(GENERIC.prior) >= MIN_THRESHOLD)
            })
            .collect();
        let expected = [
            (["Urea", "", "30", "mg/dL", "< 500"], false),
            (printed, false),
            (["Creatinina", "", "5", "mg/dL", "< 500"], false),
        ];
        assert_eq!(read, expected, "{limit:?}");
    }
    Ok(())
}

/// The words of a limit alone in the name column are no section and no part of a name. The lines around them
/// are read as if they were not there, and the results beside them wait.
#[test]
fn a_limit_in_the_name_column_is_no_section_and_no_name() {
    let heading: Line<'_> = &[(56.0, "ORINA")];
    let glucose: Line<'_> = &[(56.0, "Glucosa"), (245.0, "86"), (400.0, "mg/dL"), (460.0, "< 500")];
    let creatinine: Line<'_> = &[(56.0, "Creatinina"), (245.0, "5"), (400.0, "mg/dL"), (460.0, "< 500")];
    let calcium: Line<'_> = &[(56.0, "Calcio"), (245.0, "9"), (400.0, "mg/dL"), (460.0, "< 500")];
    let name: Line<'_> = &[(56.0, "Creatinina")];
    let value: Line<'_> = &[(245.0, "5"), (400.0, "mg/dL"), (460.0, "< 500")];
    for words in ["Inferior a", "INFERIOR A", "(o menos)"] {
        let limit: Line<'_> = &[(56.0, words)];
        // lines 20 apart stand alone; lines 12 apart belong together
        let far = [(140.0, glucose), (160.0, limit), (180.0, creatinine), (200.0, calcium)];
        let above_a_value = [(140.0, glucose), (160.0, limit), (172.0, value), (192.0, calcium)];
        let below_a_result = [(140.0, glucose), (160.0, creatinine), (172.0, limit), (192.0, calcium)];
        let inside_a_wrapped_row = [
            (140.0, glucose),
            (160.0, name),
            (172.0, limit),
            (184.0, value),
            (204.0, calcium),
        ];
        // the name of the second row, and whether the first and the last row wait
        for (body, second, waits) in [
            (&far[..], "Creatinina", (true, false)),
            (&above_a_value[..], "", (true, false)),
            (&below_a_result[..], "Creatinina", (false, true)),
            (&inside_a_wrapped_row[..], "Creatinina", (true, false)),
        ] {
            let lines = [&[(100.0, LIMIT_COLUMNS), (120.0, heading)][..], body].concat();
            let rows = placed_rows(&lines);
            let read: Vec<_> = rows
                .iter()
                .map(|row| {
                    let waits = row.conf(GENERIC.prior) < MIN_THRESHOLD;
                    (row.text("name"), row.text("value"), waits)
                })
                .collect();
            let expected = [
                ("Glucosa", "86", waits.0),
                (second, "5", true),
                ("Calcio", "9", waits.1),
            ];
            assert_eq!(read, expected, "{lines:?}");
            for row in &rows {
                assert_eq!(row.section.as_deref(), Some("ORINA"), "{lines:?}");
                assert_eq!(row.specimen.as_deref(), Some("urine"), "{lines:?}");
            }
        }
    }
}

/// A unit whose last letters only look like the words of a limit holds nothing.
#[test]
fn a_unit_that_ends_in_the_letters_of_a_limit_does_not_wait() -> anyhow::Result<()> {
    for (unit, waits) in [("factor less", false), ("factor or less", true)] {
        let row = [(56.0, "Creatinina"), (245.0, "90"), (400.0, unit), (480.0, "< 100")];
        let (cells, stored) = limit_row(LIMIT_COLUMNS, &row)?;
        assert_eq!(cells, ["Creatinina", "", "90"]);
        assert_eq!(stored, !waits, "{unit}");
    }
    Ok(())
}

/// A limit below a result in the reference column belongs to the range, and one word alone can be the
/// lab's own flag. Neither makes a result wait.
#[test]
fn a_limit_in_a_wrapped_range_does_not_hold_the_result() -> anyhow::Result<()> {
    for next in [(460.0, "Inferior a"), (200.0, "above")] {
        let rows = limit_rows(
            LIMIT_FLAG_COLUMNS,
            &[
                (
                    629.0,
                    &[
                        (56.0, "Colesterol total"),
                        (245.0, "130"),
                        (400.0, "mg/dL"),
                        (460.0, "Adultos:"),
                    ],
                ),
                (617.0, &[next]),
                (
                    593.0,
                    &[(56.0, "Glucosa"), (245.0, "86"), (400.0, "mg/dL"), (460.0, "70 - 100")],
                ),
            ],
        )?;
        let read: Vec<_> = rows
            .iter()
            .filter(|(cells, _)| !cells[0].is_empty())
            .map(|(cells, stored)| (cells[2].as_str(), *stored))
            .collect();
        assert_eq!(read, [("130", true), ("86", true)], "{next:?}");
    }
    Ok(())
}

/// Rows with a plain result are read and stored as before. The name of a test is never judged, and a
/// flag of one word or a remark is no limit.
#[test]
fn ordinary_results_beside_limit_words_do_not_wait() -> anyhow::Result<()> {
    let remarks: Line<'_> = &[
        (56.0, "Prueba"),
        (200.0, "Resultado"),
        (267.0, "Estado"),
        (400.0, "Unidades"),
        (460.0, "Referencia"),
    ];
    for (name, flag, value, unit, range) in [
        ("Glucosa 120 min", "", "130", "mg/dL", "Hasta 140"),
        ("Tiempo de sangría", "", "5", "min", "2 - 7"),
        ("Time above", "", "12", "%", "5 - 20"),
        ("Tiempo inferior a", "", "16", "%", "5 - 20"),
        ("Lipoproteína a", "", "12", "mg/dL", "< 50"),
        ("Colesterol no HDL", "", "130", "mg/dL", "Inferior a 160"),
        ("Glucosa", "Alto", "186", "mg/dL", "70 - 100"),
        ("Glucosa", "above", "186", "mg/dL", "70 - 100"),
        ("Glucosa", "H", "186", "mg/dL", "70 - 100"),
        ("Creatinina", "", "< 0,9", "mg/dL", "< 1,2"),
    ] {
        let mut row = vec![(56.0, name), (245.0, value), (400.0, unit), (460.0, range)];
        if !flag.is_empty() {
            row.push((200.0, flag));
        }
        let (cells, stored) = limit_row(LIMIT_FLAG_COLUMNS, &row)?;
        assert_eq!(cells, [name, flag, value]);
        assert!(stored, "{name} {flag}");
    }
    for remark in ["Superior a lo normal", "Validado"] {
        let row = [
            (56.0, "Glucosa"),
            (200.0, "186"),
            (267.0, remark),
            (400.0, "mg/dL"),
            (460.0, "70 - 100"),
        ];
        let (cells, stored) = limit_row(remarks, &row)?;
        assert_eq!(cells, ["Glucosa", "", "186"]);
        assert!(stored, "{remark}");
    }
    Ok(())
}

/// The last words of a long name can start inside the result column. They run on from the name, so
/// they are no limit.
#[test]
fn a_name_that_ends_in_the_result_column_keeps_its_last_words() -> anyhow::Result<()> {
    for (before, name) in [
        ("Time ", "Time above"),
        ("Time ", "Time less than"),
        ("Tiempo ", "Tiempo inferior a"),
    ] {
        let start = 240.0 - text_width(before, Font::Regular, 10.0);
        let row = [(start, name), (320.0, "12"), (400.0, "%"), (460.0, "5 - 20")];
        let (cells, stored) = limit_row(LIMIT_COLUMNS, &row)?;
        assert_eq!(cells, [name, "", "12"]);
        assert!(!stored, "{name}");
    }
    Ok(())
}

/// A late row whose name column ends in a denied limit stays a row.
#[test]
fn a_denied_limit_in_a_late_name_does_not_drop_the_row() -> anyhow::Result<()> {
    let header: Line<'_> = &[
        (56.0, "Prueba"),
        (245.0, "Resultado"),
        (340.0, "Unidades"),
        (433.0, "Referencia"),
    ];
    let rows = limit_rows(
        header,
        &[
            (
                629.0,
                &[(56.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (433.0, "70 - 100")],
            ),
            (
                611.0,
                &[(56.0, "Sodio"), (245.0, "142"), (340.0, "mmol/L"), (433.0, "135 - 145")],
            ),
            (
                499.0,
                &[
                    (56.0, "Ferritina plasmática"),
                    (177.0, "No superior a"),
                    (239.8, "5"),
                    (340.0, "ng/mL"),
                    (433.0, "15 - 150"),
                ],
            ),
        ],
    )?;
    let read: Vec<_> = rows
        .iter()
        .map(|(cells, stored)| (cells[0].as_str(), cells[2].as_str(), *stored))
        .collect();
    // the reader never judges a name: the import holds the last row, as no test has that name
    assert_eq!(
        read,
        [
            ("Glucosa", "86", true),
            ("Sodio", "142", true),
            ("Ferritina plasmática No superior a", "5", true)
        ]
    );
    Ok(())
}

/// A note about the method below a result is no result of its own.
#[test]
fn a_method_note_with_a_number_adds_no_row() -> anyhow::Result<()> {
    let header: Line<'_> = &[(245.0, "Resultado"), (340.0, "Unidades"), (433.0, "Referencia")];
    let glucose: Line<'_> = &[(176.0, "Glucosa"), (245.0, "86"), (340.0, "mg/dL"), (433.0, "70 - 100")];
    let sodium: Line<'_> = &[
        (176.0, "Sodio"),
        (245.0, "142"),
        (340.0, "mmol/L"),
        (433.0, "135 - 145"),
    ];
    for note in [(191.0, "Creatinina (Jaffé, lote B42)"), (203.0, "Técnica de 2 puntos")] {
        let rows = limit_rows(header, &[(629.0, glucose), (611.0, &[note]), (593.0, sodium)])?;
        let names: Vec<_> = rows.iter().map(|(cells, _)| cells[0].as_str()).collect();
        assert_eq!(names, ["Glucosa", "Sodio"], "{}", note.1);
    }
    Ok(())
}

/// Imports a matched report with `lines` and one plain result below `header`. Only the plain result may
/// be stored; the limit waits for a person with its words. Returns it as stored once accepted.
async fn accepted_limit(header: Line<'_>, lines: &[(f64, Line<'_>)]) -> anyhow::Result<Value> {
    let plain: Line<'_> = &[
        (56.0, "Bilirrubina total"),
        (245.0, "1,2"),
        (340.0, "mg/dL"),
        (433.0, "< 1,3"),
    ];
    let head: [(f64, Line<'_>); 4] = [
        (752.0, &[(56.0, "Informe de análisis clínicos")]),
        (
            734.0,
            &[(56.0, "Paciente: Alex Rivera   Fecha de nacimiento: 14/05/1979")],
        ),
        (716.0, &[(56.0, "Fecha de toma: 18/06/2026")]),
        (647.0, header),
    ];
    let mut pdf = Pdf::new();
    for &(y, words) in head.iter().chain(lines).chain(&[(593.0, plain)]) {
        for &(x, text) in words {
            pdf.draw_string("Vera", 10.0, x, y, text, None);
        }
    }
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf.finish(), "held-limit.pdf").await?;
    let options = ImportOptions {
        threshold: MIN_THRESHOLD,
        ocr: false,
    };
    let summary = import_pdf_opts(&mut c, &e.blobs, doc, false, options).await?;
    let stored = obs(&mut c, doc).await?;
    let stored: Vec<_> = stored.iter().map(|row| row["printed_name"].as_str()).collect();
    assert_eq!(stored, [Some("Bilirrubina total")], "{:?}", summary.reasons);
    let mut queued = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(queued.len(), 1);
    let id = uuid(&queued[0]["id"]);
    let held = queued.remove(0)["payload"]["observation"].take();
    assert_eq!(held["printed_name"], "Creatinina", "{lines:?}");
    assert_eq!(held["printed_value"], "inferior a 0,9", "{lines:?}");
    accept(&mut c, id, e.fam.user("alex"), None).await?;
    let rows = obs(&mut c, doc).await?;
    let row = rows.iter().find(|row| row["printed_name"] == "Creatinina");
    Ok(row.cloned().unwrap_or_default())
}

/// The import never stores a limit in words by itself, wherever a denial of it was printed. A person who
/// accepts one stores the limit, not an exact number.
#[tokio::test]
async fn a_limit_in_words_is_never_stored_without_a_person() -> anyhow::Result<()> {
    let columns: Line<'_> = &[
        (56.0, "Prueba"),
        (245.0, "Resultado"),
        (340.0, "Unidades"),
        (433.0, "Referencia"),
    ];
    let flagged: Line<'_> = &[
        (56.0, "Prueba"),
        (200.0, "Marca"),
        (245.0, "Resultado"),
        (340.0, "Unidades"),
        (433.0, "Referencia"),
    ];
    let limit: Line<'static> = &[
        (56.0, "Creatinina"),
        (245.0, "inferior a 0,9"),
        (340.0, "mg/dL"),
        (433.0, "≤ 1,2"),
    ];
    let with = |words: Line<'static>| [&limit[..1], words, &limit[1..]].concat();
    let split = with(&[(203.0, "H"), (213.0, "N"), (222.5, "o")]);
    let marked = with(&[(210.0, "No*")]);
    let above: Line<'_> = &[(224.0, "*"), (238.0, "No")];
    let cases: [(Line<'_>, Vec<(f64, Line<'_>)>); 4] = [
        (columns, vec![(617.0, limit)]),
        (flagged, vec![(617.0, &split[..])]),
        (flagged, vec![(617.0, &marked[..])]),
        (columns, vec![(629.0, above), (617.0, limit)]),
    ];
    for (header, lines) in cases {
        let row = accepted_limit(header, &lines).await?;
        assert_eq!(row["value_cmp"], "<", "{lines:?}");
        assert_eq!(row["value_num"].to_string(), "0.9", "{lines:?}");
    }
    Ok(())
}

/// A report read before the limits were known can hold an exact number that is wrong. A copy of it is read
/// for itself, and its limit waits. The copy of a report read by this version is still linked.
#[tokio::test]
async fn a_report_read_by_the_version_before_lends_no_result_to_a_copy() -> anyhow::Result<()> {
    let config = |code: &str| Sha256::digest(format!("{code}|{ENGINE}{ENGINE_VERSION}|generic")).to_vec();
    let mut w = report("Informe de análisis clínicos");
    line(&mut w, 647.0, LIMIT_FLAG_COLUMNS);
    line(
        &mut w,
        629.0,
        &[
            (56.0, "Creatinina"),
            (196.0, "Inferior a"),
            (252.0, "0,9"),
            (400.0, "mg/dL"),
            (460.0, "< 1,2"),
        ],
    );
    let pdf = w.finish().pdf;
    assert_eq!(extract(&pdf)?.config_hash(), config(CODE_VERSION));
    let e = env().await?;
    let mut c = e.conn().await?;
    let original = e.store_pdf(&mut c, &pdf, "original.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;
    // stored as the exact number, as the version before did without a person
    for item in items(&mut c, original, Some("candidate_row")).await? {
        accept(&mut c, uuid(&item["id"]), e.fam.user("alex"), None).await?;
    }
    let stored = obs(&mut c, original).await?;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0]["printed_value"], "0,9");
    assert_eq!(stored[0]["value_cmp"], Value::Null);

    let same = e.store_pdf(&mut c, &reshared(&pdf, "same version"), "same.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, same, false).await?;
    assert_eq!(
        copy_citations(&mut c, same).await?,
        [("0,9".into(), uuid(&stored[0]["id"]))]
    );

    sqlx::query("update extraction_run set config_hash = $2 where document_id = any($1)")
        .bind(vec![original, same])
        .bind(config("b-16"))
        .execute(&mut *c)
        .await?;
    let later = e
        .store_pdf(&mut c, &reshared(&pdf, "later version"), "later.pdf")
        .await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, later, false).await?;
    assert!(copy_citations(&mut c, later).await?.is_empty());
    assert_eq!(items(&mut c, later, Some("candidate_row")).await?.len(), 1);
    Ok(())
}
