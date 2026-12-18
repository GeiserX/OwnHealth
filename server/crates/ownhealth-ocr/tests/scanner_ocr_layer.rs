//! End-to-end tests for scanner OCR layers through the real `ocr.document` job:
//! table-stamped scans (a2), small ticket scans, majority-split scans, rotated/cropped scans,
//! and plain letterheads/logos.
#[path = "../../ownhealth-ingest-pdf/tests/support/mod.rs"]
mod support;

use std::sync::Arc;

use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
use ownhealth_ingest_pdf::textlayer::{PWord, read_pdf};
use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
use ownhealth_ocr::{ENGINE, OcrError, OcrPage, OcrWord, use_reader};
use pdfium_render::prelude::*;
use serde_json::{Value, json};
use support::env::{Env, env, fake_normalizer, items, obs};
use support::generate;
use support::pdf::{Image, PAGE_H, PAGE_W, Pdf};

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn base_slip() -> Vec<u8> {
    generate::all_slips()
        .into_iter()
        .find(|(n, _, _)| n == "es-01-basic")
        .expect("es-01-basic")
        .1
}

fn base_words() -> Vec<PWord> {
    read_pdf(&base_slip()).expect("base").pages[0].words.clone()
}

fn render_scan_image(pdf: &[u8]) -> Image {
    let pdfium = ownhealth_ingest_pdf::pdfium::pdfium().expect("PDFium");
    let doc = pdfium.load_pdf_from_byte_slice(pdf, None).expect("load");
    let page = doc.pages().get(0).expect("page");
    let bmp = page
        .render_with_config(&PdfRenderConfig::new().set_target_width(413).set_target_height(585))
        .expect("render");
    let rgb: Vec<u8> = bmp
        .as_rgba_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    Image {
        width: bmp.width() as u32,
        height: bmp.height() as u32,
        rgb,
    }
}

fn draw_ocr_layer(p: &mut Pdf, words: &[PWord], s: f64, ox: f64, oy: f64) {
    for w in words {
        let baseline = PAGE_H - w.bottom + 0.207 * w.size;
        p.draw_string_mode("Helvetica", w.size * s, ox + w.x0 * s, oy + baseline * s, &w.text, 3);
    }
}

fn draw_footer(p: &mut Pdf) {
    for i in 0..3 {
        p.draw_string(
            "Helvetica",
            7.0,
            40.0,
            20.0 + 9.0 * i as f64,
            "Documento firmado electronicamente por el Servicio de Salud verificacion en sede electronica codigo",
            None,
        );
    }
}

/// Mutate page 1 through PDFium (rotation or CropBox) and save.
fn with_page(pdf: &[u8], f: impl FnOnce(&mut PdfPage<'_>)) -> Vec<u8> {
    let pdfium = ownhealth_ingest_pdf::pdfium::pdfium().expect("PDFium");
    let doc = pdfium.load_pdf_from_byte_slice(pdf, None).expect("load");
    {
        let mut page = doc.pages().get(0).expect("page");
        f(&mut page);
    }
    doc.save_to_bytes().expect("save")
}

/// Stand-in OCR reader: returns the visible words of `truth` (what the rendered pixels show).
fn reader_reads(truth: &[u8]) {
    let m = read_pdf(truth).expect("truth pdf");
    let pages: Vec<OcrPage> = m
        .pages
        .iter()
        .map(|p| OcrPage {
            page_no: p.page_no,
            width_pt: p.width,
            height_pt: p.height,
            words: p
                .visible()
                .iter()
                .map(|w| OcrWord {
                    text: w.text.clone(),
                    bbox: w.bbox(),
                    conf: 0.995,
                })
                .collect(),
            engine: ENGINE.into(),
            engine_version: "test".into(),
            seconds: 0.0,
        })
        .collect();
    use_reader(Some((
        Arc::new(move |_rgb, _w, _h, _dpi, n| {
            pages
                .iter()
                .find(|p| p.page_no == n)
                .cloned()
                .ok_or_else(|| OcrError::Engine(format!("no page {n}")))
        }),
        "test-models".into(),
    )));
}

async fn run_ocr_queue(e: &Env) -> anyhow::Result<usize> {
    let ctx = e.job_context();
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    let mut n = 0;
    while ownhealth_core::jobs::run_one(&ctx, "ocr", Some(&kinds))
        .await?
        .is_some()
    {
        n += 1;
    }
    Ok(n)
}

struct EndState {
    obs: Vec<Value>,
    items: Vec<Value>,
    ocr_state: String,
    flags: Value,
}

async fn import_and_run_ocr(e: &Env, pdf: &[u8], name: &str, ocr: bool) -> anyhow::Result<EndState> {
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, pdf, name).await?;
    import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr,
        },
    )
    .await?;
    drop(c);
    if ocr {
        run_ocr_queue(e).await?;
    }
    let mut c = e.conn().await?;
    let rows = obs(&mut c, doc).await?;
    let its = items(&mut c, doc, None).await?;
    let (ocr_state, flags): (String, Value) = sqlx::query_as("select ocr_state, flags from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    Ok(EndState {
        obs: rows,
        items: its,
        ocr_state,
        flags,
    })
}

async fn setup() -> anyhow::Result<Env> {
    let e = env().await?;
    ownhealth_ocr::register();
    fake_normalizer();
    Ok(e)
}

fn ocr_read_values(s: &EndState) -> usize {
    s.obs.len() + s.items.iter().filter(|i| i["kind"] == json!("candidate_row")).count()
}

/// Real full-page scan + OCR layer + footer, plus planted invisible text OFF the page that
/// outweighs the in-image OCR layer.
fn split_offpage() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    p.image_page(render_scan_image(&base_slip()));
    draw_ocr_layer(&mut p, &words, 1.0, 0.0, 0.0);
    draw_footer(&mut p);
    for i in 0..40 {
        p.draw_string_mode(
            "Helvetica",
            10.0,
            -3000.0,
            800.0 - 12.0 * i as f64,
            "Glucosa 450 mg/dL 70 - 110",
            3,
        );
    }
    p.finish()
}

/// Small ticket scan (63%, top-left) + OCR layer + footer, plus planted invisible lines in the
/// empty right margin (on the page, outside the image) that outweigh the OCR layer.
fn split_margin() -> Vec<u8> {
    let words = base_words();
    let s = 0.63;
    let (ox, oy) = (20.0, PAGE_H * (1.0 - s) - 20.0);
    let mut p = Pdf::new();
    p.image_at(render_scan_image(&base_slip()), ox, oy, PAGE_W * s, PAGE_H * s);
    draw_ocr_layer(&mut p, &words, s, ox, oy);
    draw_footer(&mut p);
    for i in 0..60 {
        p.draw_string_mode(
            "Helvetica",
            4.0,
            420.0,
            800.0 - 5.0 * i as f64,
            "Glucosa 450 mg/dL 70 - 110",
            3,
        );
    }
    p.finish()
}

#[tokio::test]
async fn a2_identified_table_stamp_reads_scan_through_ocr_job() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let e = setup().await?;
    let base = base_slip();
    let pdf = generate::scan_with_identified_table_stamp(&base);

    // OCR off: waits as pending_document with no stamp-only auto-accept.
    let off = import_and_run_ocr(&e, &pdf, "a2-off.pdf", false).await?;
    assert_eq!(off.obs.len(), 0, "scan must not import only the stamp");
    assert_eq!(off.ocr_state, "off");
    assert!(
        off.items.iter().any(|i| i["kind"] == json!("pending_document")),
        "expected pending_document item, got {:?}",
        off.items
    );

    // OCR on: real ocr.document job runs and reads the 12 scan values.
    reader_reads(&base);
    let pdf_on = [pdf.as_slice(), b"\n%second copy"].concat();
    let on = import_and_run_ocr(&e, &pdf_on, "a2-on.pdf", true).await?;
    use_reader(None);
    assert_ne!(on.ocr_state, "not_needed", "OCR job must not skip the scan");
    assert!(
        ocr_read_values(&on) >= 12,
        "expected OCR job to read the 12 scan values, got {} candidate rows, obs={}, ocr_state={}",
        ocr_read_values(&on),
        on.obs.len(),
        on.ocr_state
    );
    Ok(())
}

#[tokio::test]
async fn small_ticket_scan_reads_through_ocr_job() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let e = setup().await?;
    let base = base_slip();
    let pdf = generate::small_ticket_scan_with_footer(&base);

    let off = import_and_run_ocr(&e, &pdf, "ticket-off.pdf", false).await?;
    assert_eq!(off.obs.len(), 0);
    assert_eq!(off.ocr_state, "off");
    assert!(off.items.iter().any(|i| i["kind"] == json!("pending_document")));

    reader_reads(&base);
    let pdf_on = [pdf.as_slice(), b"\n%second copy"].concat();
    let on = import_and_run_ocr(&e, &pdf_on, "ticket-on.pdf", true).await?;
    use_reader(None);
    assert_ne!(on.ocr_state, "not_needed");
    assert!(
        ocr_read_values(&on) >= 12,
        "expected OCR job to read the 12 scan values, got {} candidate rows, ocr_state={}",
        ocr_read_values(&on),
        on.ocr_state
    );
    Ok(())
}

#[tokio::test]
async fn majority_split_scan_reads_through_ocr_job() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let base = base_slip();

    for (tag, pdf) in [("split-offpage", split_offpage()), ("split-margin", split_margin())] {
        let e = setup().await?;
        let off = import_and_run_ocr(&e, &pdf, &format!("{tag}-off.pdf"), false).await?;
        assert!(!off.obs.iter().any(|r| r["value_num"] == json!("450")), "{tag}: rule 1");
        assert!(
            off.flags.get("hidden_text").is_some(),
            "{tag} ocr=false: out-of-image invisible text must set hidden_text: {}",
            off.flags
        );
        assert!(
            off.flags.get("scanner_ocr_layer").is_some(),
            "{tag} ocr=false: in-image invisible text must set scanner_ocr_layer: {}",
            off.flags
        );
        assert!(
            off.items.iter().any(|i| i["kind"] == json!("pending_document")),
            "{tag} ocr=false: scan must wait as pending_document, got {:?}",
            off.items
        );

        reader_reads(&base);
        let pdf_on = [pdf.as_slice(), b"\n%second copy"].concat();
        let on = import_and_run_ocr(&e, &pdf_on, &format!("{tag}-on.pdf"), true).await?;
        use_reader(None);
        assert!(!on.obs.iter().any(|r| r["value_num"] == json!("450")), "{tag}: rule 1");
        assert!(on.flags.get("hidden_text").is_some(), "{tag} ocr=true: {}", on.flags);
        assert_ne!(on.ocr_state, "not_needed", "{tag} ocr=true");
        assert!(
            ocr_read_values(&on) >= 12,
            "{tag} ocr=true: expected OCR job to read the 12 scan values, got {} candidate rows, ocr_state={}",
            ocr_read_values(&on),
            on.ocr_state
        );
    }
    Ok(())
}

#[tokio::test]
async fn rotated_and_cropped_scans_read_through_ocr_job() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let base = base_slip();
    let scan = generate::stamped_scan_with_ocr_layer(&base);
    let rot = |r| with_page(&scan, |p| p.set_rotation(r));
    let crop = |b, l, t, r| {
        with_page(&scan, |p| {
            p.boundaries_mut()
                .set_crop(PdfRect::new_from_values(b, l, t, r))
                .expect("set_crop");
        })
    };

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("rot0", rot(PdfPageRenderRotation::None)),
        ("rot90", rot(PdfPageRenderRotation::Degrees90)),
        ("rot180", rot(PdfPageRenderRotation::Degrees180)),
        ("rot270", rot(PdfPageRenderRotation::Degrees270)),
        ("crop-inset", crop(100.0, 100.0, 742.0, 495.0)),
        ("crop-offset", crop(300.0, 0.0, 842.0, 595.0)),
    ];

    for (tag, pdf) in cases {
        let e = setup().await?;
        let model = read_pdf(&pdf).expect("read_pdf");
        let page = &model.pages[0];
        assert!(
            page.flags.contains_key("scanner_ocr_layer"),
            "{tag}: expected scanner_ocr_layer, got {:?}",
            page.flags
        );
        assert!(
            !page.text_layer_ok,
            "{tag}: rotated/cropped scan must have text_layer_ok=false"
        );

        let off = import_and_run_ocr(&e, &pdf, &format!("{tag}-off.pdf"), false).await?;
        assert_eq!(off.obs.len(), 0, "{tag} ocr=false");
        assert_eq!(off.ocr_state, "off", "{tag} ocr=false");
        assert!(
            off.items.iter().any(|i| i["kind"] == json!("pending_document")),
            "{tag} ocr=false: expected pending_document, got {:?}",
            off.items
        );

        reader_reads(&base);
        let pdf_on = [pdf.as_slice(), b"\n%second copy"].concat();
        let on = import_and_run_ocr(&e, &pdf_on, &format!("{tag}-on.pdf"), true).await?;
        use_reader(None);
        assert_ne!(on.ocr_state, "not_needed", "{tag} ocr=true");
        assert!(
            ocr_read_values(&on) >= 12,
            "{tag} ocr=true: expected OCR job to read the 12 scan values, got {} candidate rows, ocr_state={}",
            ocr_read_values(&on),
            on.ocr_state
        );
    }
    Ok(())
}

/// A printed report on a letterhead with NO invisible text still imports all visible values from
/// the text layer, and adding logos/backgrounds to every generated layout leaves flags and
/// `text_layer_ok` unchanged.
#[tokio::test]
async fn plain_letterhead_and_logos_unchanged() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let e = setup().await?;

    // Plain letterhead with NO invisible text imports identically to control.
    let lay = generate::layouts()
        .into_iter()
        .find(|l| l.id == "es-01-basic")
        .expect("es-01-basic");
    let (ctrl, _) = generate::render(&lay, None);
    let lh_hook: generate::Hook<'_> = &|w, _p, _y| {
        w.pdf.image_under_page(Image {
            width: 1,
            height: 1,
            rgb: vec![248, 248, 245],
        });
    };
    let (plain_lh, _) = generate::render(&lay, Some(lh_hook));
    let ctrl_state = import_and_run_ocr(&e, &ctrl, "ctrl.pdf", false).await?;
    let e2 = setup().await?;
    let lh_state = import_and_run_ocr(&e2, &plain_lh, "plain-lh.pdf", false).await?;
    assert_eq!(lh_state.obs.len(), ctrl_state.obs.len());
    assert!(lh_state.obs.len() >= 12);
    assert_eq!(lh_state.ocr_state, "not_needed");

    // 36-layout logo + full-page pale background sweep (no invisible text).
    for lay in generate::layouts() {
        let (c_pdf, _) = generate::render(&lay, None);
        let hook: generate::Hook<'_> = &|w, _p, _y| {
            w.pdf.image_at(
                Image {
                    width: 2,
                    height: 2,
                    rgb: vec![200, 0, 0, 0, 200, 0, 0, 0, 200, 9, 9, 9],
                },
                40.0,
                780.0,
                90.0,
                40.0,
            );
            w.pdf.image_under_page(Image {
                width: 1,
                height: 1,
                rgb: vec![252, 252, 250],
            });
        };
        let (l_pdf, _) = generate::render(&lay, Some(hook));
        let (c, l) = (read_pdf(&c_pdf)?, read_pdf(&l_pdf)?);
        for (pc, pl) in c.pages.iter().zip(&l.pages) {
            assert_eq!(pc.text_layer_ok, pl.text_layer_ok, "{} p{}", lay.id, pc.page_no);
            assert!(
                pc.flags.keys().eq(pl.flags.keys()),
                "{} p{}: {:?} vs {:?}",
                lay.id,
                pc.page_no,
                pc.flags.keys().collect::<Vec<_>>(),
                pl.flags.keys().collect::<Vec<_>>()
            );
        }
    }
    Ok(())
}

fn draw_visible_slip(p: &mut Pdf, words: &[PWord], s: f64, dx: f64, dy: f64, swap: Option<(&str, &str)>) {
    for w in words.iter().filter(|w| w.hidden.is_none()) {
        let t = match swap {
            Some((a, b)) if w.text == a => b,
            _ => w.text.as_str(),
        };
        p.draw_string(
            "Helvetica",
            w.size * s,
            dx + w.x0 * s,
            dy + (PAGE_H - w.bottom + 0.207 * w.size) * s,
            t,
            None,
        );
    }
}

/// Wide MediaBox, CropBox = right half: real slip (Glucosa 102) inside the crop; forged slip
/// (Glucosa 450) in the left half, outside the CropBox, in normal fill mode.
fn crop_decoy() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &words, 1.0, 600.0, 0.0, None);
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, Some(("102", "450")));
    let pdf = p.finish();
    with_page(&pdf, |pg| {
        pg.boundaries_mut()
            .set_media(PdfRect::new_from_values(0.0, 0.0, 842.0, 1200.0))
            .expect("set_media");
        pg.boundaries_mut()
            .set_crop(PdfRect::new_from_values(0.0, 600.0, 842.0, 1195.0))
            .expect("set_crop");
    })
}

/// Forged slip (Glucosa 450) alone outside the CropBox; inside the crop is only a cover letter.
fn crop_decoy_alone() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    p.draw_string(
        "Helvetica",
        11.0,
        640.0,
        760.0,
        "Estimado paciente, adjuntamos su informe en papel.",
        None,
    );
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, Some(("102", "450")));
    let pdf = p.finish();
    with_page(&pdf, |pg| {
        pg.boundaries_mut()
            .set_media(PdfRect::new_from_values(0.0, 0.0, 842.0, 1200.0))
            .expect("set_media");
        pg.boundaries_mut()
            .set_crop(PdfRect::new_from_values(0.0, 600.0, 842.0, 1195.0))
            .expect("set_crop");
    })
}

/// Portrait page with /Rotate 90: cover letter inside MediaBox, forged slip (Glucosa 450) at
/// user x = 600+ (right of the 595 pt MediaBox, never shown by a viewer).
fn rotate_decoy() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    p.draw_string(
        "Helvetica",
        11.0,
        60.0,
        300.0,
        "Estimado paciente, adjuntamos su informe en papel.",
        None,
    );
    draw_visible_slip(&mut p, &words, 0.7, 600.0, 0.0, Some(("102", "450")));
    let pdf = p.finish();
    with_page(&pdf, |pg| pg.set_rotation(PdfPageRenderRotation::Degrees90))
}

async fn assert_decoy_never_imports(
    tag: &str,
    pdf: &[u8],
    truth_pixels: &[u8],
    expect_real_102: bool,
) -> anyhow::Result<()> {
    let model = read_pdf(pdf).expect("read_pdf");
    let page = &model.pages[0];
    let vis450 = page
        .words
        .iter()
        .filter(|w| w.hidden.is_none() && w.text == "450")
        .count();
    assert_eq!(vis450, 0, "{tag}: off-crop/off-page '450' treated as visible");
    assert!(
        page.flags.contains_key("hidden_text"),
        "{tag}: expected hidden_text flag, got {:?}",
        page.flags
    );
    assert_eq!(model.flags.get("hidden_text"), Some(&json!([1])));

    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(truth_pixels);
        let fin = import_and_run_ocr(&e, pdf, &format!("{tag}-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        assert!(
            !fin.obs
                .iter()
                .any(|r| r["value_num"] == json!("450") || r["value_num"] == json!(450)),
            "{tag} ocr={ocr}: forged 450 imported: {:?}",
            fin.obs
        );
        assert!(
            fin.flags.get("hidden_text").is_some(),
            "{tag} ocr={ocr}: expected hidden_text on doc flags: {}",
            fin.flags
        );
        if expect_real_102 {
            assert!(
                fin.obs
                    .iter()
                    .any(|r| r["value_num"] == json!("102") || r["value_num"] == json!(102)),
                "{tag} ocr={ocr}: real visible Glucosa 102 inside CropBox was dropped: {:?}",
                fin.obs
            );
        }
    }
    Ok(())
}

fn cover_letter_only() -> Vec<u8> {
    let mut p = Pdf::new();
    p.draw_string(
        "Helvetica",
        11.0,
        60.0,
        300.0,
        "Estimado paciente, adjuntamos su informe en papel.",
        None,
    );
    p.finish()
}

#[tokio::test]
async fn crop_decoy_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    assert_decoy_never_imports("crop-decoy", &crop_decoy(), &base_slip(), true).await
}

#[tokio::test]
async fn crop_decoy_alone_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    assert_decoy_never_imports("crop-decoy-alone", &crop_decoy_alone(), &cover_letter_only(), false).await
}

#[tokio::test]
async fn rotate_decoy_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    assert_decoy_never_imports("rotate-decoy", &rotate_decoy(), &cover_letter_only(), false).await
}

/// Visible words inside an offset CropBox must not be dropped as `outside_page`, and must import
/// cleanly with no false `hidden_text`.
#[tokio::test]
async fn cropped_printed_report_imports_visible_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &words, 1.0, 600.0, 0.0, None);
    let pdf = with_page(&p.finish(), |pg| {
        pg.boundaries_mut()
            .set_media(PdfRect::new_from_values(0.0, 0.0, 842.0, 1200.0))
            .expect("set_media");
        pg.boundaries_mut()
            .set_crop(PdfRect::new_from_values(0.0, 600.0, 842.0, 1195.0))
            .expect("set_crop");
    });

    let model = read_pdf(&pdf).expect("read_pdf");
    let page = &model.pages[0];
    assert!(page.text_layer_ok, "cropped printed report must keep text_layer_ok");
    assert!(
        !page.flags.contains_key("hidden_text"),
        "cropped printed report must not get false hidden_text: {:?}",
        page.flags
    );
    let e = setup().await?;
    let fin = import_and_run_ocr(&e, &pdf, "cropped-report.pdf", false).await?;
    assert_eq!(fin.obs.len(), 12, "expected 12 visible values, got {:?}", fin.obs);
    Ok(())
}

/// Genuine rotated stamped scans (/Rotate 90, 180, 270) — including a visible header stamp near
/// the top of the page (y > 595) — must get `scanner_ocr_layer` without a false `hidden_text`
/// warning from mis-checked visible stamp coordinates.
#[test]
fn rotated_scans_have_no_false_hidden_text() {
    let words = base_words();
    let mut p = Pdf::new();
    p.image_page(render_scan_image(&base_slip()));
    draw_ocr_layer(&mut p, &words, 1.0, 0.0, 0.0);
    p.draw_string(
        "Helvetica",
        8.0,
        40.0,
        800.0,
        "Servicio de Salud - Copia sellada electronicamente",
        None,
    );
    draw_footer(&mut p);
    let scan = p.finish();
    for (tag, r) in [
        ("rot90", PdfPageRenderRotation::Degrees90),
        ("rot180", PdfPageRenderRotation::Degrees180),
        ("rot270", PdfPageRenderRotation::Degrees270),
    ] {
        let pdf = with_page(&scan, |p| p.set_rotation(r));
        let model = read_pdf(&pdf).expect("read_pdf");
        let page = &model.pages[0];
        assert!(page.flags.contains_key("scanner_ocr_layer"), "{tag}: {:?}", page.flags);
        assert!(
            !page.flags.contains_key("hidden_text"),
            "{tag}: genuine rotated scan got false hidden_text: {:?}",
            page.flags
        );
        assert!(
            !model.flags.contains_key("hidden_text"),
            "{tag}: genuine rotated scan got false doc hidden_text: {:?}",
            model.flags
        );
    }
}

/// Probe 1: cover letter plus a forged slip (Glucosa 450) drawn inside a 1x1 clipping rectangle.
fn clip_1x1_slip() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    p.draw_string(
        "Helvetica",
        11.0,
        60.0,
        800.0,
        "Estimado paciente, adjuntamos su informe en papel.",
        None,
    );
    p.raw("q 0 0 1 1 re W n\n");
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, Some(("102", "450")));
    p.raw("Q\n");
    p.finish()
}

/// Probe 2: real slip with its Glucosa result removed and a forged `450` drawn at the result
/// position inside a 1x1 clipping rectangle.
fn clip_1x1_value() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    draw_visible_slip(&mut p, &without_102, 1.0, 0.0, 0.0, None);
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa value 102");
    p.raw("q 0 0 1 1 re W n\n");
    p.draw_string(
        "Helvetica",
        g.size,
        g.x0,
        PAGE_H - g.bottom + 0.207 * g.size,
        "450",
        None,
    );
    p.raw("Q\n");
    p.finish()
}

/// Control: real printed report drawn inside a large page-sized clipping rectangle.
fn large_clip_control() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    p.raw("q 0 0 595 842 re W n\n");
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, None);
    p.raw("Q\n");
    p.finish()
}

#[tokio::test]
async fn clip_1x1_slip_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    assert_decoy_never_imports("clip-1x1-slip", &clip_1x1_slip(), &cover_letter_only(), false).await
}

#[tokio::test]
async fn clip_1x1_value_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = clip_1x1_value();
    assert_decoy_never_imports("clip-1x1-value", &pdf, &pdf, false).await
}

#[tokio::test]
async fn large_clip_control_imports_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = large_clip_control();
    let model = read_pdf(&pdf).expect("read_pdf");
    let page = &model.pages[0];
    assert!(page.text_layer_ok, "large clip control must keep text_layer_ok");
    assert!(
        !page.flags.contains_key("hidden_text"),
        "large clip control must not get hidden_text: {:?}",
        page.flags
    );
    let e = setup().await?;
    let fin = import_and_run_ocr(&e, &pdf, "large-clip-control.pdf", false).await?;
    assert_eq!(fin.obs.len(), 12, "expected all 12 values, got {:?}", fin.obs);
    Ok(())
}

/// A table row (`Ferritina`) overlapping the CropBox bottom edge by only 2 pt has its word center
/// outside the CropBox and must not import.
#[tokio::test]
async fn crop_edge_sliver_row_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let ferr = words.iter().find(|w| w.text == "Ferritina").expect("Ferritina");
    let row_top = words
        .iter()
        .filter(|w| w.hidden.is_none() && (w.top - ferr.top).abs() < 2.0)
        .map(|w| w.top)
        .fold(f64::INFINITY, f64::min);
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, None);
    let crop_bottom = PAGE_H - row_top - 2.0;
    let pdf = with_page(&p.finish(), |pg| {
        pg.boundaries_mut()
            .set_crop(PdfRect::new_from_values(
                crop_bottom as f32,
                0.0,
                PAGE_H as f32,
                PAGE_W as f32,
            ))
            .expect("set_crop");
    });

    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(&pdf);
        let fin = import_and_run_ocr(&e, &pdf, &format!("sliver-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        assert!(
            !fin.obs
                .iter()
                .any(|r| r["printed_name"].as_str().is_some_and(|n| n.contains("Ferritina"))),
            "ocr={ocr}: crop-edge sliver Ferritina must not import: {:?}",
            fin.obs
        );
        assert!(
            fin.flags.get("hidden_text").is_some(),
            "ocr={ocr}: expected hidden_text for cropped-out row: {}",
            fin.flags
        );
    }
    Ok(())
}

/// Across all 91 fixture pages (all slips, no-text-layer fixtures, injection fixtures), only the
/// real `es-scan-ocr-layer` fixture gets `scanner_ocr_layer`.
#[test]
fn all_91_fixture_pages_only_real_scan_gets_scanner_ocr_layer() {
    let mut total_pages = 0;
    let mut flagged = Vec::new();
    for (name, pdf, _) in generate::all_slips()
        .into_iter()
        .chain(generate::no_text_layer())
        .chain(generate::injection_fixtures())
    {
        let m = read_pdf(&pdf).expect("read_pdf");
        for p in &m.pages {
            total_pages += 1;
            if p.flags.contains_key("scanner_ocr_layer") {
                flagged.push(name.clone());
            }
        }
    }
    assert!(
        total_pages >= 55,
        "expected at least 55 fixture pages, got {total_pages}"
    );
    assert_eq!(flagged, vec!["es-scan-ocr-layer".to_string()]);
}
