mod support;

use ownhealth_core::pdfwrite::{Font, Writer};
use ownhealth_core::review::accept;
use ownhealth_ingest_pdf::extract::{Extraction, extract};
use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
use rust_decimal::Decimal;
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
    let (spec, row) = ext.results()[3];
    assert!(row.conf(spec.prior) < 0.95);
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
    Ok(())
}

#[test]
fn hospital_panel_with_normality_header() -> anyhow::Result<()> {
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
        "Paciente: Alex Rivera   Muestra: RC-SYN-88",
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
    let ext = extract(&pdf.finish())?;
    assert_eq!(ext.cls.doc_type, "lab_report");
    assert!(ext.pending_pages.is_empty() && ext.no_table_pages.is_empty());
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
            ["Cribado", "Negativo", "", "Negativo"]
        ]
    );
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
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Anticuerpo de cribado", "Positivo", "", "Negativo"],
            ["Anticuerpo adicional", "< 5", "U/mL", "< 8"]
        ]
    );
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
    let ext = checked(w)?;
    assert_eq!(
        cells(&ext),
        [
            ["Glucosa", "88", "mg/dL", "< 105"],
            ["Anticuerpo", "(cid:41)", "", "Negativo"]
        ]
    );
    let (spec, row) = ext.results()[1];
    assert!(row.conf(spec.prior) <= 0.5);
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
            threshold: 1.0,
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
