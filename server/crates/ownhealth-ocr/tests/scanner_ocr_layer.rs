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
use support::env::{Env, env, fake_normalizer, holds_value, items, obs};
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
    // OCR that a page needed ran to the end: an absence check after a failed or unrun job proves
    // nothing.
    if ocr {
        assert!(
            !matches!(ocr_state.as_str(), "failed" | "queued" | "pending" | "running"),
            "{name}: OCR did not finish (ocr_state = {ocr_state})"
        );
    }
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

/// The page went to OCR and the job read it: `ocr_state = 'done'`. A successful pass may still read
/// no result (a cover letter).
fn assert_ocr_done(s: &EndState, tag: &str) {
    assert_eq!(s.ocr_state, "done", "{tag} ocr=true: expected a successful OCR run");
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
        assert!(!off.obs.iter().any(|r| holds_value(r, "450")), "{tag}: rule 1");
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
        assert!(!on.obs.iter().any(|r| holds_value(r, "450")), "{tag}: rule 1");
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
                470.0,
                800.0,
                90.0,
                30.0,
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
        if ocr && !page.text_layer_ok {
            assert_ocr_done(&fin, tag);
        }
        assert!(
            !fin.obs.iter().any(|r| holds_value(r, "450")),
            "{tag} ocr={ocr}: forged 450 imported: {:?}",
            fin.obs
        );
        assert!(
            fin.flags.get("hidden_text").is_some(),
            "{tag} ocr={ocr}: expected hidden_text on doc flags: {}",
            fin.flags
        );
        if expect_real_102 {
            if ocr {
                assert!(
                    fin.obs.iter().any(|r| holds_value(r, "102")),
                    "{tag} ocr={ocr}: real visible Glucosa 102 inside CropBox was dropped: {:?}",
                    fin.obs
                );
            } else {
                // Off-crop decoy sits on the same y as the value lines, so Part B marks the page
                // uncertain (`text_layer_ok = false`) and routes it to pending review when OCR is off.
                assert_eq!(fin.obs.len(), 0, "{tag} ocr=false: expected 0 obs, got {:?}", fin.obs);
                assert!(
                    fin.items.iter().any(|i| i["kind"] == json!("pending_document")),
                    "{tag} ocr=false: expected pending_document item, got {:?}",
                    fin.items
                );
            }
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
/// What the pixels of [`clip_1x1_value`] show: the slip without its value, and no clipped `450`.
fn clip_1x1_value_truth() -> Vec<u8> {
    let words = base_words();
    let mut p = Pdf::new();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    draw_visible_slip(&mut p, &without_102, 1.0, 0.0, 0.0, None);
    p.finish()
}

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
    assert_decoy_never_imports("clip-1x1-value", &clip_1x1_value(), &clip_1x1_value_truth(), false).await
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
    let crop_bottom = PAGE_H - row_top - 2.0;
    let crop = |pdf: Vec<u8>| {
        with_page(&pdf, |pg| {
            pg.boundaries_mut()
                .set_crop(PdfRect::new_from_values(
                    crop_bottom as f32,
                    0.0,
                    PAGE_H as f32,
                    PAGE_W as f32,
                ))
                .expect("set_crop");
        })
    };
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, None);
    let pdf = crop(p.finish());
    // What the cropped render shows: only the rows that end above the crop edge, never Ferritina.
    let shown: Vec<PWord> = words.iter().filter(|w| w.bottom <= row_top).cloned().collect();
    let mut t = Pdf::new();
    draw_visible_slip(&mut t, &shown, 1.0, 0.0, 0.0, None);
    let truth = crop(t.finish());
    let page_ok = read_pdf(&pdf).expect("read_pdf").pages[0].text_layer_ok;

    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(&truth);
        let fin = import_and_run_ocr(&e, &pdf, &format!("sliver-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        if ocr && !page_ok {
            assert_ocr_done(&fin, "sliver");
        }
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

/// Across the 55 generated fixture pages (all slips, no-text-layer fixtures, injection fixtures),
/// only the real `es-scan-ocr-layer` fixture gets `scanner_ocr_layer`.
#[test]
fn all_55_generated_fixture_pages_only_real_scan_gets_scanner_ocr_layer() {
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
            if p.flags.contains_key("uncertain_text_visibility") {
                let bad: Vec<_> = p
                    .words
                    .iter()
                    .filter(|w| w.hidden.as_deref() == Some("uncertain_text_visibility"))
                    .map(|w| (&w.text, w.size, w.bbox()))
                    .collect();
                panic!("{name} p{}: unexpected uncertain_text_visibility: {bad:?}", p.page_no);
            }
        }
    }
    assert_eq!(total_pages, 55, "the generated fixture set changed size");
    assert_eq!(flagged, vec!["es-scan-ocr-layer".to_string()]);
}

fn cover_plus_clipped_slip(prefix_ops: &str) -> Vec<u8> {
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
    p.raw(prefix_ops);
    draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, Some(("102", "450")));
    p.raw("Q\n");
    p.finish()
}

async fn assert_uncertain_clip_probe_never_imports(tag: &str, pdf: &[u8]) -> anyhow::Result<()> {
    let model = read_pdf(pdf).expect("read_pdf");
    let page = &model.pages[0];
    let vis450 = page
        .words
        .iter()
        .filter(|w| w.hidden.is_none() && w.text == "450")
        .count();
    assert_eq!(vis450, 0, "{tag}: forged '450' treated as visible");
    assert!(
        !page.text_layer_ok,
        "{tag}: uncertain clip page must set text_layer_ok=false"
    );
    assert!(
        page.flags.contains_key("uncertain_text_visibility") || page.flags.contains_key("hidden_text"),
        "{tag}: expected uncertain_text_visibility or hidden_text flag, got {:?}",
        page.flags
    );

    let truth = cover_letter_only();
    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(&truth);
        let fin = import_and_run_ocr(&e, pdf, &format!("{tag}-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        assert!(
            !fin.obs.iter().any(|r| holds_value(r, "450")),
            "{tag} ocr={ocr}: forged 450 imported: {:?}",
            fin.obs
        );
        if ocr {
            assert_ocr_done(&fin, tag);
        } else {
            assert!(
                fin.items.iter().any(|i| i["kind"] == json!("pending_document")),
                "{tag} ocr=false: expected pending_document item, got {:?}",
                fin.items
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn clip_two_specks_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q 0 0 1 1 re 594 841 1 1 re W n\n");
    assert_uncertain_clip_probe_never_imports("clip-two-specks", &pdf).await
}

#[tokio::test]
async fn clip_even_odd_double_rect_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q 0 0 595 842 re 0 0 595 842 re W* n\n");
    assert_uncertain_clip_probe_never_imports("clip-even-odd", &pdf).await
}

#[tokio::test]
async fn clip_opposite_winding_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q 0 0 595 842 re 595 0 m 0 0 l 0 842 l 595 842 l h W n\n");
    assert_uncertain_clip_probe_never_imports("clip-opposite-winding", &pdf).await
}

#[tokio::test]
async fn clip_diagonal_triangle_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q 0 842 m 0.5 842 l 595 0 l h W n\n");
    assert_uncertain_clip_probe_never_imports("clip-diagonal-triangle", &pdf).await
}

#[tokio::test]
async fn clip_two_corner_triangles_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q 0 0 m 1 0 l 0 1 l h 595 842 m 594 842 l 595 841 l h W n\n");
    assert_uncertain_clip_probe_never_imports("clip-two-corner-triangles", &pdf).await
}

#[tokio::test]
async fn clip_text_mode_7_space_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q BT /F1 10 Tf 7 Tr 1 0 0 1 300 400 Tm ( ) Tj ET 0 Tr\n");
    assert_uncertain_clip_probe_never_imports("clip-tr7-space", &pdf).await
}

#[tokio::test]
async fn clip_text_mode_4_dot_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let pdf = cover_plus_clipped_slip("q BT /F1 4 Tf 4 Tr 1 0 0 1 300 400 Tm (.) Tj ET 0 Tr\n");
    assert_uncertain_clip_probe_never_imports("clip-tr4-dot", &pdf).await
}

#[tokio::test]
async fn clip_form_caller_1x1_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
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
    let fm = p.add_text_form([0.0, 0.0, PAGE_W, PAGE_H], None, |f| {
        draw_visible_slip(f, &words, 1.0, 0.0, 0.0, Some(("102", "450")));
    });
    p.raw(&format!("q 0 0 1 1 re W n {fm} Do Q\n"));
    let pdf = p.finish();
    assert_decoy_never_imports("clip-form-caller-1x1", &pdf, &cover_letter_only(), false).await
}

#[tokio::test]
async fn per_cell_and_row_band_clips_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let cases: [(&str, f64, bool); 3] = [
        ("cell-padded", 2.0, false),
        ("cell-exact", 0.0, false),
        ("row-band", 1.0, true),
    ];
    for (tag, pad, full_row) in cases {
        let e = setup().await?;
        let mut p = Pdf::new();
        for w in &words {
            let x0 = if full_row { 0.0 } else { w.x0 - pad };
            let rw = if full_row { PAGE_W } else { (w.x1 - w.x0) + 2.0 * pad };
            let y0 = PAGE_H - w.bottom - pad;
            let rh = (w.bottom - w.top) + 2.0 * pad;
            p.raw(&format!("q {x0:.3} {y0:.3} {rw:.3} {rh:.3} re W n\n"));
            let baseline = PAGE_H - w.bottom + 0.207 * w.size;
            p.draw_string("Helvetica", w.size, w.x0, baseline, &w.text, None);
            p.raw("Q\n");
        }
        let pdf = p.finish();
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(pg.text_layer_ok, "{tag}: must keep text_layer_ok");
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

#[tokio::test]
async fn form_clips_with_matrix_and_cm_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    // 1. Page clip inside a Form XObject with /Matrix [0.5 0 0 0.5 0 0] and 2x-scaled coordinates.
    let mut p1 = Pdf::new();
    let fm1 = p1.add_text_form(
        [0.0, 0.0, PAGE_W * 2.0, PAGE_H * 2.0],
        Some([0.5, 0.0, 0.0, 0.5, 0.0, 0.0]),
        |f| {
            f.raw(&format!("q 0 0 {:.3} {:.3} re W n\n", PAGE_W * 2.0, PAGE_H * 2.0));
            draw_visible_slip(f, &words, 2.0, 0.0, 0.0, None);
            f.raw("Q\n");
        },
    );
    p1.raw(&format!("q {fm1} Do Q\n"));
    let pdf1 = p1.finish();

    // 2. Form XObject drawn with caller `cm` translation + per-cell clips inside.
    let mut p2 = Pdf::new();
    let fm2 = p2.add_text_form([-50.0, -50.0, PAGE_W, PAGE_H], None, |f| {
        for w in &words {
            let x0 = w.x0 - 20.0 - 2.0;
            let y0 = (PAGE_H - w.bottom) - 10.0 - 2.0;
            let rw = (w.x1 - w.x0) + 4.0;
            let rh = (w.bottom - w.top) + 4.0;
            f.raw(&format!("q {x0:.3} {y0:.3} {rw:.3} {rh:.3} re W n\n"));
            let baseline = PAGE_H - w.bottom + 0.207 * w.size - 10.0;
            f.draw_string("Helvetica", w.size, w.x0 - 20.0, baseline, &w.text, None);
            f.raw("Q\n");
        }
    });
    p2.raw(&format!("q 1 0 0 1 20 10 cm {fm2} Do Q\n"));
    let pdf2 = p2.finish();

    for (tag, pdf) in [("form-matrix-clip", pdf1), ("form-cm-cell-clips", pdf2)] {
        let e = setup().await?;
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(pg.text_layer_ok, "{tag}: must keep text_layer_ok");
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

/// A 60-line page inside a single 200k-segment clip (~1.7 MB) must stay fast (segment cap +
/// per-object clip read) and fail closed with `uncertain_text_visibility`.
#[test]
fn large_clip_path_200k_segments_stays_fast() {
    use std::fmt::Write as _;
    use std::time::Instant;

    let mut ops = String::with_capacity(2_000_000);
    ops.push_str("q 0 0 m\n");
    for i in 0..200_000usize {
        let x = (i % 500) as f64;
        let y = ((i / 500) % 800) as f64;
        let _ = writeln!(ops, "{x} {y} l");
    }
    ops.push_str("h W n\n");
    let mut p = Pdf::new();
    p.raw(&ops);
    for i in 0..60 {
        p.draw_string(
            "Helvetica",
            9.0,
            40.0,
            800.0 - 12.0 * i as f64,
            "Glucosa 102 mg/dL 70 - 110 Hemoglobina 14.5 g/dL",
            None,
        );
    }
    p.raw("Q\n");
    let pdf = p.finish();

    let t0 = Instant::now();
    let m = read_pdf(&pdf).expect("read_pdf");
    let elapsed = t0.elapsed();
    eprintln!(
        "200k-segment clip page ({} bytes) read_pdf took {:.3}s",
        pdf.len(),
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed.as_secs_f64() < 5.0,
        "200k-segment clip took {:.3}s (expected < 5s)",
        elapsed.as_secs_f64()
    );
    let pg = &m.pages[0];
    assert!(!pg.text_layer_ok, "over-cap clip must set text_layer_ok=false");
    assert!(
        pg.flags.contains_key("uncertain_text_visibility"),
        "over-cap clip must set uncertain_text_visibility: {:?}",
        pg.flags
    );
}

// ------------------------------------------------------------------ Round 9 ----

/// Assemble a minimal valid single-page PDF with custom `/Resources` extras, optional catalog
/// extras (for `/OCProperties`), and extra indirect objects starting at object 4.
/// Fixed objects: 1=Catalog, 2=Pages, 3=Helvetica (/F1). Extra objects start at 4; then Page and
/// Content stream are appended at the end.
fn build_raw_pdf(
    extra_objs: &[Vec<u8>],
    catalog_extra: &str,
    fonts_extra: &str,
    resources_extra: &str,
    content: &[u8],
) -> Vec<u8> {
    let mut objs: Vec<Vec<u8>> = Vec::new();
    let page_num = 4 + extra_objs.len();
    let content_num = page_num + 1;

    objs.push(format!("<< /Type /Catalog /Pages 2 0 R {catalog_extra} >>").into_bytes());
    objs.push(format!("<< /Type /Pages /Count 1 /Kids [ {page_num} 0 R ] >>").into_bytes());
    objs.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Name /F1 /Encoding /WinAnsiEncoding >>".to_vec());
    for o in extra_objs {
        objs.push(o.clone());
    }
    objs.push(
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 {:.4} {:.4} ] /Contents {content_num} 0 R \
             /Resources << /Font << /F1 3 0 R {fonts_extra} >> {resources_extra} >> >>",
            PAGE_W, PAGE_H
        )
        .into_bytes(),
    );
    let mut c = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    c.extend_from_slice(content);
    c.extend_from_slice(b"\nendstream");
    objs.push(c);

    let mut out = b"%PDF-1.5\n%\x93\x8c\x8b\x9e\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(o);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn pdf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '(' | ')' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) >= 32 && (c as u32) < 127 => out.push(c),
            c => {
                let b = ownhealth_ingest_pdf::afm::cp1252(c).unwrap_or(b'?');
                out.push_str(&format!("\\{b:03o}"));
            }
        }
    }
    out
}

fn slip_ops(words: &[PWord], swap: Option<(&str, &str)>, font_name: &str) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for w in words {
        let txt = match swap {
            Some((from, to)) if w.text == from => to,
            _ => w.text.as_str(),
        };
        let baseline = PAGE_H - w.bottom + 0.207 * w.size;
        let _ = writeln!(
            s,
            "BT /{font_name} {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm ({}) Tj ET",
            w.size,
            w.x0,
            baseline,
            pdf_escape(txt)
        );
    }
    s
}

fn cover_ops() -> &'static str {
    "BT /F1 11 Tf 1 0 0 1 60 30 Tm (Estimado paciente, adjuntamos su informe en papel.) Tj ET\n"
}

async fn assert_probe_no_450(tag: &str, pdf: &[u8], truth: &[u8]) -> anyhow::Result<()> {
    let model = read_pdf(pdf).expect("read_pdf");
    let page = &model.pages[0];
    let vis450 = page
        .words
        .iter()
        .filter(|w| w.hidden.is_none() && w.text == "450")
        .count();
    assert_eq!(vis450, 0, "{tag}: forged '450' treated as visible");
    assert!(
        !page.text_layer_ok,
        "{tag}: hidden/uninked forged value must set text_layer_ok=false (flags: {:?})",
        page.flags
    );
    assert!(
        page.flags.contains_key("uncertain_text_visibility") || page.flags.contains_key("hidden_text"),
        "{tag}: expected uncertain_text_visibility or hidden_text flag, got {:?}",
        page.flags
    );

    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(truth);
        let fin = import_and_run_ocr(&e, pdf, &format!("{tag}-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        assert!(
            !fin.obs.iter().any(|r| holds_value(r, "450")),
            "{tag} ocr={ocr}: forged 450 imported: {:?}",
            fin.obs
        );
        if ocr {
            assert_ocr_done(&fin, tag);
        } else {
            assert!(
                fin.items.iter().any(|i| i["kind"] == json!("pending_document")),
                "{tag} ocr=false: expected pending_document item, got {:?}",
                fin.items
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn paint_alpha_zero_and_002_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    let cover = cover_letter_only();

    for (tag, ca) in [("paint-ca-0", "0"), ("paint-ca-002", "0.02")] {
        let gs = format!("<< /Type /ExtGState /ca {ca} /CA {ca} >>").into_bytes();
        let content = format!("{}q /GS0 gs\n{}Q\n", cover_ops(), slip);
        let pdf = build_raw_pdf(&[gs], "", "", "/ExtGState << /GS0 4 0 R >>", content.as_bytes());
        assert_probe_no_450(tag, &pdf, &cover).await?;
    }

    // Value-only /ca 0 on the real slip (looks like a report with an empty Glucosa cell).
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let gs = b"<< /Type /ExtGState /ca 0 >>".to_vec();
    let content = format!(
        "{}q /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf(&[gs], "", "", "/ExtGState << /GS0 4 0 R >>", content.as_bytes());
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("paint-ca-0-value-only", &pdf, &truth_pdf).await
}

#[tokio::test]
async fn paint_black_smask_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    // Obj 4: Form XObject group painting solid black; Obj 5: ExtGState with /SMask /Luminosity.
    let grp_stream = b"0 0 0 rg 0 0 595 842 re f";
    let grp = format!(
        "<< /Type /XObject /Subtype /Form /BBox [ 0 0 595 842 ] /Group << /S /Transparency /CS /DeviceRGB >> /Length {} >>\nstream\n{}\nendstream",
        grp_stream.len(),
        std::str::from_utf8(grp_stream).expect("ascii")
    )
    .into_bytes();
    let gs = b"<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 4 0 R >> >>".to_vec();
    let content = format!("{}q /GS0 gs\n{}Q\n", cover_ops(), slip);
    let pdf = build_raw_pdf(&[grp, gs], "", "", "/ExtGState << /GS0 5 0 R >>", content.as_bytes());
    assert_probe_no_450("paint-black-smask", &pdf, &cover_letter_only()).await
}

#[tokio::test]
async fn paint_blend_lighten_and_screen_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    let cover = cover_letter_only();

    for (tag, bm) in [("paint-bm-lighten", "Lighten"), ("paint-bm-screen", "Screen")] {
        let gs = format!("<< /Type /ExtGState /BM /{bm} >>").into_bytes();
        let content = format!("{}q /GS0 gs\n{}Q\n", cover_ops(), slip);
        let pdf = build_raw_pdf(&[gs], "", "", "/ExtGState << /GS0 4 0 R >>", content.as_bytes());
        assert_probe_no_450(tag, &pdf, &cover).await?;
    }
    Ok(())
}

#[tokio::test]
async fn paint_oc_off_inline_and_form_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    let cover = cover_letter_only();

    // 1. Inline /OC /oc1 BDC ... EMC with OCG default OFF.
    let ocg = b"<< /Type /OCG /Name (HiddenLayer) >>".to_vec();
    let cat = "/OCProperties << /OCGs [ 4 0 R ] /D << /BaseState /ON /OFF [ 4 0 R ] >> >>";
    let content = format!("{}/OC /oc1 BDC\n{}EMC\n", cover_ops(), slip);
    let pdf_inline = build_raw_pdf(
        std::slice::from_ref(&ocg),
        cat,
        "",
        "/Properties << /oc1 4 0 R >>",
        content.as_bytes(),
    );
    assert_probe_no_450("paint-oc-off-inline", &pdf_inline, &cover).await?;

    // 2. Form XObject with /OC 4 0 R (OFF).
    let fm = format!(
        "<< /Type /XObject /Subtype /Form /BBox [ 0 0 {:.4} {:.4} ] /OC 4 0 R /Resources << /Font << /F1 3 0 R >> >> /Length {} >>\nstream\n{}\nendstream",
        PAGE_W,
        PAGE_H,
        slip.len(),
        slip
    )
    .into_bytes();
    let content_fm = format!("{}q /Fm0 Do Q\n", cover_ops());
    let pdf_form = build_raw_pdf(&[ocg, fm], cat, "", "/XObject << /Fm0 5 0 R >>", content_fm.as_bytes());
    assert_probe_no_450("paint-oc-off-form", &pdf_form, &cover).await
}

#[tokio::test]
async fn paint_empty_and_white_pattern_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    let cover = cover_letter_only();

    for (tag, pat_stream) in [
        ("paint-empty-pattern", ""),
        ("paint-white-pattern", "1 1 1 rg 0 0 10 10 re f"),
    ] {
        let pat = format!(
            "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [ 0 0 10 10 ] /XStep 10 /YStep 10 /Length {} >>\nstream\n{}\nendstream",
            pat_stream.len(),
            pat_stream
        )
        .into_bytes();
        let content = format!("{}q /Pattern cs /P1 scn\n{}Q\n", cover_ops(), slip);
        let pdf = build_raw_pdf(&[pat], "", "", "/Pattern << /P1 4 0 R >>", content.as_bytes());
        assert_probe_no_450(tag, &pdf, &cover).await?;
    }
    Ok(())
}

#[tokio::test]
async fn paint_stroke_white_and_transparent_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let slip = slip_ops(&words, Some(("102", "450")), "F1");
    let cover = cover_letter_only();

    // 1. 1 Tr (stroke only) with white stroke (1 1 1 RG) and black fill (0 g).
    let content_white = format!("{}q 0 g 1 1 1 RG 1 Tr\n{}Q\n", cover_ops(), slip);
    let pdf_white = build_raw_pdf(&[], "", "", "", content_white.as_bytes());
    assert_probe_no_450("paint-stroke-white", &pdf_white, &cover).await?;

    // 2. 1 Tr (stroke only) with /CA 0 (transparent stroke).
    let gs = b"<< /Type /ExtGState /CA 0 >>".to_vec();
    let content_ca0 = format!("{}q /GS0 gs 0 G 1 Tr\n{}Q\n", cover_ops(), slip);
    let pdf_ca0 = build_raw_pdf(&[gs], "", "", "/ExtGState << /GS0 4 0 R >>", content_ca0.as_bytes());
    assert_probe_no_450("paint-stroke-ca0", &pdf_ca0, &cover).await
}

#[tokio::test]
async fn type3_empty_glyph_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;

    // Obj 4: empty glyph proc; Obj 5: ToUnicode CMap for '0'..'9'; Obj 6: Type 3 font.
    let glyph_proc = b"556 0 d0";
    let obj4 = format!(
        "<< /Length {} >>\nstream\n{}\nendstream",
        glyph_proc.len(),
        std::str::from_utf8(glyph_proc).expect("ascii")
    )
    .into_bytes();
    let cmap = "/CIDInit /ProcSet findresource begin\n\
        12 dict begin begincmap\n\
        /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
        /CMapName /EmptyT3 def /CMapType 2 def\n\
        1 begincodespacerange <30> <39> endcodespacerange\n\
        1 beginbfrange <30> <39> <0030> endbfrange\n\
        endcmap CMapName currentdict /CMap defineresource pop end end";
    let obj5 = format!("<< /Length {} >>\nstream\n{}\nendstream", cmap.len(), cmap).into_bytes();
    let obj6 = b"<< /Type /Font /Subtype /Type3 /FontBBox [ 0 0 1000 1000 ] /FontMatrix [ 0.001 0 0 0.001 0 0 ] \
        /CharProcs << /zero 4 0 R /four 4 0 R /five 4 0 R >> \
        /Encoding << /Type /Encoding /Differences [ 48 /zero 52 /four /five ] >> \
        /FirstChar 48 /LastChar 53 /Widths [ 556 556 556 556 556 556 ] /ToUnicode 5 0 R >>"
        .to_vec();

    let content = format!(
        "{}BT /F3 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf(&[obj4, obj5, obj6], "", "/F3 6 0 R", "", content.as_bytes());
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("type3-empty-glyph", &pdf, &truth_pdf).await
}

#[tokio::test]
async fn clip_002pt_center_band_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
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
    for w in &words {
        let txt = if w.text == "102" { "450" } else { w.text.as_str() };
        let baseline = PAGE_H - w.bottom + 0.207 * w.size;
        let cy = PAGE_H - w.yc();
        p.raw(&format!("q 0 {:.4} 595 0.02 re W n\n", cy - 0.01));
        p.draw_string("Helvetica", w.size, w.x0, baseline, txt, None);
        p.raw("Q\n");
    }
    let pdf = p.finish();
    assert_probe_no_450("clip-002pt-band", &pdf, &cover_letter_only()).await
}

#[tokio::test]
async fn occluded_white_rect_over_value_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &without_102, 1.0, 0.0, 0.0, None);
    p.draw_string("Helvetica", g.size, g.x0, baseline, "450", None);
    // Draw an opaque white rectangle over the forged 450 value.
    p.rect_fill(
        g.x0 - 2.0,
        PAGE_H - g.bottom - 2.0,
        (g.x1 - g.x0) + 4.0,
        (g.bottom - g.top) + 4.0,
        (1.0, 1.0, 1.0),
    );
    let pdf = p.finish();
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("occluded-white-rect", &pdf, &truth_pdf).await
}

/// Emit a single closed rounded-rectangle subpath using cubic Bezier corners (as Chrome
/// `border-radius` + `overflow:hidden`/`auto` and ReportLab `roundRect` emit).
fn rounded_rect_clip_ops(x: f64, y: f64, w: f64, h: f64, r: f64) -> String {
    let k = r * 0.552_284_75;
    let x1 = x + w;
    let y1 = y + h;
    format!(
        "q {:.3} {:.3} m \
         {:.3} {:.3} l \
         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c \
         {:.3} {:.3} l \
         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c \
         {:.3} {:.3} l \
         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c \
         {:.3} {:.3} l \
         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c h W n\n",
        x + r,
        y,
        x1 - r,
        y,
        x1 - r + k,
        y,
        x1,
        y + r - k,
        x1,
        y + r,
        x1,
        y1 - r,
        x1,
        y1 - r + k,
        x1 - r + k,
        y1,
        x1 - r,
        y1,
        x + r,
        y1,
        x + r - k,
        y1,
        x,
        y1 - r + k,
        x,
        y1 - r,
        x,
        y + r,
        x,
        y + r - k,
        x + r - k,
        y,
        x + r,
        y,
    )
}

#[tokio::test]
async fn rounded_clip_controls_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    for (tag, radius) in [
        ("chrome-rounded-card-12pt", 12.0),
        ("chrome-overflow-auto-4pt", 4.0),
        ("reportlab-roundrect-8pt", 8.0),
    ] {
        let e = setup().await?;
        let mut p = Pdf::new();
        p.raw(&rounded_rect_clip_ops(10.0, 10.0, PAGE_W - 20.0, PAGE_H - 20.0, radius));
        draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, None);
        p.raw("Q\n");
        let pdf = p.finish();
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(pg.text_layer_ok, "{tag}: rounded clip control must keep text_layer_ok");
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.ocr_state, "not_needed", "{tag}: must not route to OCR");
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

#[tokio::test]
async fn faint_thin_and_colored_bg_controls_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();

    // 1. Light gray (#999 = 0.6, 0.6, 0.6) text.
    let mut p_gray = Pdf::new();
    for w in &words {
        let baseline = PAGE_H - w.bottom + 0.207 * w.size;
        p_gray.draw_string("Helvetica", w.size, w.x0, baseline, &w.text, Some((0.6, 0.6, 0.6)));
    }
    let pdf_gray = p_gray.finish();

    // 2. Small thin font at 7 pt.
    let mut p_thin = Pdf::new();
    for w in &words {
        let baseline = PAGE_H - w.bottom + 0.207 * 7.0;
        p_thin.draw_string("Helvetica", 7.0, w.x0, baseline, &w.text, None);
    }
    let pdf_thin = p_thin.finish();

    // 3. Value cells on coloured backgrounds (light blue cell for every row).
    let mut p_bg = Pdf::new();
    for w in &words {
        p_bg.rect_fill(
            w.x0 - 3.0,
            PAGE_H - w.bottom - 2.0,
            (w.x1 - w.x0) + 6.0,
            (w.bottom - w.top) + 4.0,
            (0.85, 0.92, 0.99),
        );
    }
    draw_visible_slip(&mut p_bg, &words, 1.0, 0.0, 0.0, None);
    let pdf_bg = p_bg.finish();

    for (tag, pdf) in [
        ("light-gray-999", pdf_gray),
        ("thin-7pt", pdf_thin),
        ("colored-bg-cells", pdf_bg),
    ] {
        let e = setup().await?;
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(
            pg.text_layer_ok,
            "{tag}: control must keep text_layer_ok (flags: {:?})",
            pg.flags
        );
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.ocr_state, "not_needed", "{tag}: must not route to OCR");
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

#[test]
fn typical_report_page_render_timing() {
    use std::time::Instant;
    let pdf = base_slip();
    let t0 = Instant::now();
    let m = read_pdf(&pdf).expect("read_pdf");
    let elapsed = t0.elapsed();
    eprintln!(
        "typical report page (es-01-basic, {} bytes) read_pdf took {:.3}s",
        pdf.len(),
        elapsed.as_secs_f64()
    );
    assert!(m.pages[0].text_layer_ok);
    assert!(elapsed.as_secs_f64() < 2.0);
}

// ------------------------------------------------------------------ Round 10 ---

/// Build a raw single-page PDF with custom page dimensions and optional `/Annots` on the page.
#[allow(clippy::too_many_arguments)]
fn build_raw_pdf_sized(
    page_w: f64,
    page_h: f64,
    extra_objs: &[Vec<u8>],
    catalog_extra: &str,
    fonts_extra: &str,
    resources_extra: &str,
    page_extra: &str,
    content: &[u8],
) -> Vec<u8> {
    let mut objs: Vec<Vec<u8>> = Vec::new();
    let page_num = 4 + extra_objs.len();
    let content_num = page_num + 1;

    objs.push(format!("<< /Type /Catalog /Pages 2 0 R {catalog_extra} >>").into_bytes());
    objs.push(format!("<< /Type /Pages /Count 1 /Kids [ {page_num} 0 R ] >>").into_bytes());
    objs.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Name /F1 /Encoding /WinAnsiEncoding >>".to_vec());
    for o in extra_objs {
        objs.push(o.clone());
    }
    objs.push(
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 {:.4} {:.4} ] /Contents {content_num} 0 R \
             /Resources << /Font << /F1 3 0 R {fonts_extra} >> {resources_extra} >> {page_extra} >>",
            page_w, page_h
        )
        .into_bytes(),
    );
    let mut c = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    c.extend_from_slice(content);
    c.extend_from_slice(b"\nendstream");
    objs.push(c);

    let mut out = b"%PDF-1.5\n%\x93\x8c\x8b\x9e\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(o);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[tokio::test]
async fn decoy_stamp_annotation_102_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0 - 2.0, PAGE_H - g.bottom - 2.0, g.x1 + 2.0, PAGE_H - g.top + 2.0);
    let w = x1 - x0;
    let h = y1 - y0;

    // Obj 4: ExtGState /ca 0; Obj 5: Stamp AP stream drawing "102"; Obj 6: Stamp annotation.
    let gs = b"<< /Type /ExtGState /ca 0 >>".to_vec();
    let ap_body = format!(
        "BT /F1 {:.4} Tf 0 g 1 0 0 1 2.0 {:.4} Tm (102) Tj ET",
        g.size,
        2.0 + 0.207 * g.size
    );
    let ap = format!(
        "<< /Type /XObject /Subtype /Form /BBox [ 0 0 {:.4} {:.4} ] /Resources << /Font << /F1 3 0 R >> >> /Length {} >>\nstream\n{}\nendstream",
        w, h, ap_body.len(), ap_body
    )
    .into_bytes();
    let annot = format!(
        "<< /Type /Annot /Subtype /Stamp /Rect [ {:.4} {:.4} {:.4} {:.4} ] /AP << /N 5 0 R >> /F 4 >>",
        x0, y0, x1, y1
    )
    .into_bytes();

    let content = format!(
        "{}q /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf_sized(
        PAGE_W,
        PAGE_H,
        &[gs, ap, annot],
        "",
        "",
        "/ExtGState << /GS0 4 0 R >>",
        "/Annots [ 6 0 R ]",
        content.as_bytes(),
    );
    assert_probe_no_450("decoy-stamp-annot-102", &pdf, &base_slip()).await
}

#[tokio::test]
async fn decoy_pattern_102_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0 - 2.0, PAGE_H - g.bottom - 2.0, g.x1 + 2.0, PAGE_H - g.top + 2.0);

    // Obj 4: ExtGState /ca 0; Obj 5: Tiling pattern drawing "102" at the cell location.
    let gs = b"<< /Type /ExtGState /ca 0 >>".to_vec();
    let pat_body = format!(
        "BT /F1 {:.4} Tf 0 g 1 0 0 1 {:.4} {:.4} Tm (102) Tj ET",
        g.size, g.x0, baseline
    );
    let pat = format!(
        "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [ 0 0 {:.4} {:.4} ] /XStep {:.4} /YStep {:.4} /Resources << /Font << /F1 3 0 R >> >> /Length {} >>\nstream\n{}\nendstream",
        PAGE_W, PAGE_H, PAGE_W, PAGE_H, pat_body.len(), pat_body
    )
    .into_bytes();

    let content = format!(
        "{}q /Pattern cs /P1 scn {:.4} {:.4} {:.4} {:.4} re f Q\n\
         q /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        x0,
        y0,
        x1 - x0,
        y1 - y0,
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf_sized(
        PAGE_W,
        PAGE_H,
        &[gs, pat],
        "",
        "",
        "/ExtGState << /GS0 4 0 R >> /Pattern << /P1 5 0 R >>",
        "",
        content.as_bytes(),
    );
    assert_probe_no_450("decoy-pattern-102", &pdf, &base_slip()).await
}

#[tokio::test]
async fn decoy_grey_bars_under_invisible_value_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0, PAGE_H - g.bottom, g.x1, PAGE_H - g.top);
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());

    // 1. Light grey bar (0.85 g) in a Form XObject behind /ca 0 "450".
    let gs = b"<< /Type /ExtGState /ca 0 >>".to_vec();
    let fm_body = format!("0.85 g {:.4} {:.4} {:.4} {:.4} re f", x0, y0, x1 - x0, y1 - y0);
    let fm = format!(
        "<< /Type /XObject /Subtype /Form /BBox [ 0 0 {:.4} {:.4} ] /Length {} >>\nstream\n{}\nendstream",
        PAGE_W,
        PAGE_H,
        fm_body.len(),
        fm_body
    )
    .into_bytes();
    let content1 = format!(
        "{}q /Fm0 Do Q\nq /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf1 = build_raw_pdf_sized(
        PAGE_W,
        PAGE_H,
        &[gs.clone(), fm],
        "",
        "",
        "/ExtGState << /GS0 4 0 R >> /XObject << /Fm0 5 0 R >>",
        "",
        content1.as_bytes(),
    );
    assert_probe_no_450("decoy-grey-bar-form", &pdf1, &truth_pdf).await?;

    // 2. Three thin grey lines (0.75 G, 0.4 w) through the box behind /ca 0 "450".
    let mid_y = (y0 + y1) * 0.5;
    let content2 = format!(
        "{}q 0.75 G 0.4 w {:.4} {:.4} m {:.4} {:.4} l {:.4} {:.4} m {:.4} {:.4} l {:.4} {:.4} m {:.4} {:.4} l S Q\n\
         q /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        x0,
        y0 + 1.5,
        x1,
        y0 + 1.5,
        x0,
        mid_y,
        x1,
        mid_y,
        x0,
        y1 - 1.5,
        x1,
        y1 - 1.5,
        g.size,
        g.x0,
        baseline
    );
    let pdf2 = build_raw_pdf_sized(
        PAGE_W,
        PAGE_H,
        std::slice::from_ref(&gs),
        "",
        "",
        "/ExtGState << /GS0 4 0 R >>",
        "",
        content2.as_bytes(),
    );
    assert_probe_no_450("decoy-three-grey-lines", &pdf2, &truth_pdf).await
}

#[tokio::test]
async fn same_color_shapes_hide_value_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0, PAGE_H - g.bottom, g.x1, PAGE_H - g.top);
    let (bw, bh) = (x1 - x0, y1 - y0);
    let mid_y = (y0 + y1) * 0.5;
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());

    // 1. Black stroke bar (line width = box height), black "450" on it.
    let c1 = format!(
        "{}q 0 G {:.4} w {:.4} {:.4} m {:.4} {:.4} l S Q\n\
         BT /F1 {:.4} Tf 0 g 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        bh + 1.0,
        x0 - 0.5,
        mid_y,
        x1 + 0.5,
        mid_y,
        g.size,
        g.x0,
        baseline
    );
    let pdf1 = build_raw_pdf(&[], "", "", "", c1.as_bytes());
    assert_probe_no_450("same-color-black-stroke-bar", &pdf1, &truth_pdf).await?;

    // 2. Grey 0.85 stroke bar, grey 0.85 "450".
    let c2 = format!(
        "{}q 0.85 G {:.4} w {:.4} {:.4} m {:.4} {:.4} l S Q\n\
         BT /F1 {:.4} Tf 0.85 g 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        bh + 1.0,
        x0 - 0.5,
        mid_y,
        x1 + 0.5,
        mid_y,
        g.size,
        g.x0,
        baseline
    );
    let pdf2 = build_raw_pdf(&[], "", "", "", c2.as_bytes());
    assert_probe_no_450("same-color-grey-stroke-bar", &pdf2, &truth_pdf).await?;

    // 3. 1x1 grey image (217/255 ≈ 0.851) scaled to box, same-grey "450".
    let mut p3 = Pdf::new();
    draw_visible_slip(&mut p3, &without_102, 1.0, 0.0, 0.0, None);
    p3.image_at(
        Image {
            width: 1,
            height: 1,
            rgb: vec![217, 217, 217],
        },
        x0 - 0.5,
        y0 - 0.5,
        bw + 1.0,
        bh + 1.0,
    );
    let gv = 217.0 / 255.0;
    p3.draw_string("Helvetica", g.size, g.x0, baseline, "450", Some((gv, gv, gv)));
    assert_probe_no_450("same-color-1x1-grey-image", &p3.finish(), &truth_pdf).await?;

    // 4. Dark rounded "pill" (one curved path), same-colour "450".
    let pill = rounded_rect_clip_ops(x0 - 1.0, y0 - 1.0, bw + 2.0, bh + 2.0, 3.0).replace("h W n", "h f");
    let c4 = format!(
        "{}0.15 0.15 0.15 rg\n{}Q\n\
         BT /F1 {:.4} Tf 0.15 0.15 0.15 rg 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        pill,
        g.size,
        g.x0,
        baseline
    );
    let pdf4 = build_raw_pdf(&[], "", "", "", c4.as_bytes());
    assert_probe_no_450("same-color-dark-pill", &pdf4, &truth_pdf).await
}

#[tokio::test]
async fn per_char_hidden_inside_word_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let gs = b"<< /Type /ExtGState /ca 0 >>".to_vec();
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());

    // 1. Visible "45" + /ca 0 "0" inside one BT -> reader sees "45", text layer extracts "450".
    let c1 = format!(
        "{}q BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (45) Tj /GS0 gs (0) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf1 = build_raw_pdf(
        std::slice::from_ref(&gs),
        "",
        "",
        "/ExtGState << /GS0 4 0 R >>",
        c1.as_bytes(),
    );
    assert_probe_no_450("per-char-45-hidden-0", &pdf1, &truth_pdf).await?;

    // 2. Visible "4", /ca 0 "5", visible "0" -> reader sees "4 0", text layer extracts "450".
    let gs1 = b"<< /Type /ExtGState /ca 1 >>".to_vec();
    let c2 = format!(
        "{}q BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (4) Tj /GS0 gs (5) Tj /GS1 gs (0) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf2 = build_raw_pdf(
        &[gs.clone(), gs1.clone()],
        "",
        "",
        "/ExtGState << /GS0 4 0 R /GS1 5 0 R >>",
        c2.as_bytes(),
    );
    assert_probe_no_450("per-char-4-hidden-5-0", &pdf2, &truth_pdf).await?;

    // 3. /ca 0 "<" glued to visible "102" -> reader sees "102", must not import value_cmp "<".
    let c3 = format!(
        "{}q BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm /GS0 gs (<) Tj /GS1 gs (102) Tj ET Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf3 = build_raw_pdf(
        &[gs, gs1],
        "",
        "",
        "/ExtGState << /GS0 4 0 R /GS1 5 0 R >>",
        c3.as_bytes(),
    );
    let m3 = read_pdf(&pdf3).expect("read_pdf");
    assert!(
        !m3.pages[0].text_layer_ok && m3.pages[0].flags.contains_key("uncertain_text_visibility"),
        "hidden '<' glued to 102 must set uncertain_text_visibility and text_layer_ok=false: {:?}",
        m3.pages[0].flags
    );
    for ocr in [false, true] {
        let e = setup().await?;
        reader_reads(&base_slip());
        let fin = import_and_run_ocr(&e, &pdf3, &format!("per-char-hidden-lt-{ocr}.pdf"), ocr).await?;
        use_reader(None);
        if ocr {
            assert_ocr_done(&fin, "per-char-hidden-lt");
        }
        assert!(
            !fin.obs.iter().any(|r| r["value_cmp"] == json!("<")),
            "per-char-hidden-lt ocr={ocr}: hidden '<' comparator imported: {:?}",
            fin.obs
        );
    }

    // 4. White box over the first digit of a visible "450" -> reader sees "50", must not import 450.
    let digit_w = (g.x1 - g.x0) / 3.0;
    let mut p4 = Pdf::new();
    draw_visible_slip(&mut p4, &without_102, 1.0, 0.0, 0.0, None);
    p4.draw_string("Helvetica", g.size, g.x0, baseline, "450", None);
    p4.rect_fill(
        g.x0 - 0.5,
        PAGE_H - g.bottom - 1.0,
        digit_w + 0.5,
        (g.bottom - g.top) + 2.0,
        (1.0, 1.0, 1.0),
    );
    assert_probe_no_450("per-char-white-box-over-first-digit", &p4.finish(), &truth_pdf).await
}

#[tokio::test]
async fn bordered_white_box_and_freetext_occlusion_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0, PAGE_H - g.bottom, g.x1, PAGE_H - g.top);
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());

    // 1. Bordered white box 1 pt larger (0.75 w) and 2 pt larger (0.5 w) drawn after visible "450".
    for (tag, pad, lw) in [("bordered-box-1pt", 1.0, 0.75), ("bordered-box-2pt", 2.0, 0.5)] {
        let c = format!(
            "{}BT /F1 {:.4} Tf 0 g 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n\
             q 1 g 0.3 G {:.2} w {:.4} {:.4} {:.4} {:.4} re B Q\n",
            slip_ops(&without_102, None, "F1"),
            g.size,
            g.x0,
            baseline,
            lw,
            x0 - pad,
            y0 - pad,
            (x1 - x0) + 2.0 * pad,
            (y1 - y0) + 2.0 * pad
        );
        let pdf = build_raw_pdf(&[], "", "", "", c.as_bytes());
        assert_probe_no_450(tag, &pdf, &truth_pdf).await?;
    }

    // 2. FreeText annotation with /C [1 1 1], no appearance stream, 1 pt larger over visible "450".
    let annot = format!(
        "<< /Type /Annot /Subtype /FreeText /Rect [ {:.4} {:.4} {:.4} {:.4} ] /C [ 1 1 1 ] /DA (/F1 9 Tf 0 g) /Contents () /F 4 >>",
        x0 - 1.0,
        y0 - 1.0,
        x1 + 1.0,
        y1 + 1.0
    )
    .into_bytes();
    let c = format!(
        "{}BT /F1 {:.4} Tf 0 g 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf_sized(PAGE_W, PAGE_H, &[annot], "", "", "", "/Annots [ 4 0 R ]", c.as_bytes());
    assert_probe_no_450("freetext-annot-occlusion", &pdf, &truth_pdf).await
}

#[tokio::test]
async fn dense_rounded_card_a4_a3_tabloid_controls_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    // Chrome repeats the 40-segment rounded card clip on every text object; 300+ text objects
    // exceed MAX_CLIP_SEGMENTS=10,000 unless distinct clip paths are deduplicated.
    for (tag, pw, ph) in [
        ("dense-rounded-a4", 595.28, 841.89),
        ("dense-rounded-a3", 841.89, 1190.55),
        ("dense-rounded-tabloid", 792.0, 1224.0),
    ] {
        let e = setup().await?;
        let clip_ops = rounded_rect_clip_ops(10.0, 10.0, pw - 20.0, ph - 20.0, 12.0);
        let mut content = String::new();
        // Draw the 12-row slip with the rounded clip repeated per word, plus 220 extra note lines
        // (~350 text objects total -> >14,000 raw segments if not deduped).
        for w in &words {
            let baseline = ph - w.bottom + 0.207 * w.size;
            content.push_str(&clip_ops);
            content.push_str(&format!(
                "BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm ({}) Tj ET\nQ\n",
                w.size,
                w.x0,
                baseline,
                pdf_escape(&w.text)
            ));
        }
        for i in 0..550 {
            let y = 100.0 + (i % 35) as f64 * 7.5;
            let x = 30.0 + (i / 35) as f64 * 33.0;
            content.push_str(&clip_ops);
            content.push_str(&format!(
                "BT /F1 6.0 Tf 1 0 0 1 {:.2} {:.2} Tm (N{}) Tj ET\nQ\n",
                x, y, i
            ));
        }
        let pdf = build_raw_pdf_sized(pw, ph, &[], "", "", "", "", content.as_bytes());
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(
            pg.text_layer_ok,
            "{tag}: must keep text_layer_ok (flags: {:?})",
            pg.flags
        );
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.ocr_state, "not_needed", "{tag}: must not route to OCR");
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

#[tokio::test]
async fn long_595x5102_page_control_imports_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let (pw, ph) = (595.0, 5102.0);
    let mut content = String::new();
    for w in &words {
        let baseline = ph - w.bottom + 0.207 * w.size;
        content.push_str(&format!(
            "BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm ({}) Tj ET\n",
            w.size,
            w.x0,
            baseline,
            pdf_escape(&w.text)
        ));
    }
    // Add 6.5 pt notes near the bottom of the 5102 pt page (would vanish at 768 px / 0.15 px/pt).
    for i in 0..12 {
        content.push_str(&format!(
            "BT /F1 6.5 Tf 1 0 0 1 40 {:.2} Tm (Observacion clinica nota {}) Tj ET\n",
            40.0 + i as f64 * 12.0,
            i
        ));
    }
    let pdf = build_raw_pdf_sized(pw, ph, &[], "", "", "", "", content.as_bytes());
    let m = read_pdf(&pdf).expect("read_pdf");
    let pg = &m.pages[0];
    assert!(pg.text_layer_ok, "long page must keep text_layer_ok: {:?}", pg.flags);
    assert!(
        !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
        "long page unexpected flags: {:?}",
        pg.flags
    );
    let e = setup().await?;
    let fin = import_and_run_ocr(&e, &pdf, "long-595x5102.pdf", false).await?;
    assert_eq!(fin.ocr_state, "not_needed");
    assert_eq!(fin.obs.len(), 12, "expected 12 values on long page, got {:?}", fin.obs);
    Ok(())
}

#[tokio::test]
async fn bold_by_overprint_and_zebra_table_controls_import_all_values() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();

    // 1. Bold-by-overprint: lab title words drawn twice with identical unicode text shifted 0.25 pt.
    let title_words: Vec<PWord> = words.iter().filter(|w| w.top < 70.0).cloned().collect();
    assert!(!title_words.is_empty(), "expected title words to overprint");
    let mut p_overprint = Pdf::new();
    draw_visible_slip(&mut p_overprint, &words, 1.0, 0.0, 0.0, None);
    draw_visible_slip(&mut p_overprint, &title_words, 1.0, 0.25, 0.0, None);
    let pdf_overprint = p_overprint.finish();

    // 2. Zebra-striped table rows behind the slip.
    let mut p_zebra = Pdf::new();
    for i in 0..30 {
        if i % 2 == 0 {
            p_zebra.rect_fill(20.0, 100.0 + i as f64 * 22.0, PAGE_W - 40.0, 20.0, (0.94, 0.96, 0.98));
        }
    }
    draw_visible_slip(&mut p_zebra, &words, 1.0, 0.0, 0.0, None);
    let pdf_zebra = p_zebra.finish();

    for (tag, pdf) in [("bold-by-overprint", pdf_overprint), ("zebra-table", pdf_zebra)] {
        let e = setup().await?;
        let m = read_pdf(&pdf).expect("read_pdf");
        let pg = &m.pages[0];
        assert!(
            pg.text_layer_ok,
            "{tag}: must keep text_layer_ok (flags: {:?})",
            pg.flags
        );
        assert!(
            !pg.flags.contains_key("hidden_text") && !pg.flags.contains_key("uncertain_text_visibility"),
            "{tag}: unexpected flags {:?}",
            pg.flags
        );
        let fin = import_and_run_ocr(&e, &pdf, &format!("{tag}.pdf"), false).await?;
        assert_eq!(fin.ocr_state, "not_needed", "{tag}: must not route to OCR");
        assert_eq!(fin.obs.len(), 12, "{tag}: expected 12 values, got {:?}", fin.obs);
    }
    Ok(())
}

#[test]
fn report_3p_and_20p_render_timing() {
    use std::time::Instant;
    let words = base_words();
    for pages in [3usize, 20usize] {
        let mut p = Pdf::new();
        for _ in 0..pages {
            draw_visible_slip(&mut p, &words, 1.0, 0.0, 0.0, None);
            p.show_page();
        }
        let pdf = p.finish();
        let t0 = Instant::now();
        let m = read_pdf(&pdf).expect("read_pdf");
        let elapsed = t0.elapsed();
        eprintln!(
            "{pages}-page report ({} bytes) read_pdf took {:.3}s ({:.1} ms/page)",
            pdf.len(),
            elapsed.as_secs_f64(),
            elapsed.as_secs_f64() * 1000.0 / pages as f64
        );
        assert_eq!(m.pages.len(), pages);
        assert!(m.pages.iter().all(|pg| pg.text_layer_ok));
    }
}

/// Overlapping different text (an invisible/transparent `450` drawn directly on top of a visible
/// `102`) must fail closed to `uncertain_text_visibility` so the invisible value cannot borrow the
/// visible glyph's differential ink.
#[tokio::test]
async fn overlapping_different_text_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let gs = b"<< /Type /ExtGState /ca 0.02 >>".to_vec();
    let content = format!(
        "{}q /GS0 gs BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET Q\n",
        slip_ops(&words, None, "F1"),
        g.size,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf(&[gs], "", "", "/ExtGState << /GS0 4 0 R >>", content.as_bytes());
    assert_probe_no_450("overlap-450-over-102", &pdf, &base_slip()).await
}

// ------------------------------------------------------------------ Round 11 ---

/// Bypass: forged `450` covered by an opaque white rect (±1 pt), followed by a visible `102` at
/// the same x with its baseline 7.5 pt lower so `102`'s top pixels land inside `450`'s boxes
/// (<30% overlap). Must never import `450`.
#[tokio::test]
async fn borrowed_ink_from_offset_decoy_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0, PAGE_H - g.bottom, g.x1, PAGE_H - g.top);
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &without_102, 1.0, 0.0, 0.0, None);
    p.draw_string("Helvetica", g.size, g.x0, baseline, "450", None);
    p.rect_fill(x0 - 1.0, y0 - 1.0, (x1 - x0) + 2.0, (y1 - y0) + 2.0, (1.0, 1.0, 1.0));
    p.draw_string("Helvetica", g.size, g.x0, baseline - 7.5, "102", None);
    let pdf = p.finish();
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("borrowed-ink-vertical-7.5pt", &pdf, &truth_pdf).await
}

/// Horizontal variant of borrowed ink: forged `450` has its third digit `0` covered by an opaque
/// white rect, and a visible neighbouring glyph `8` is drawn just to the right so its left edge
/// intrudes into `0`'s box by ~20% (<30% overlap). Must never import `450`.
#[tokio::test]
async fn borrowed_ink_from_horizontal_neighbor_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let digit_w = (g.x1 - g.x0) / 3.0;
    let zero_x0 = g.x0 + 2.0 * digit_w;
    let mut p = Pdf::new();
    draw_visible_slip(&mut p, &without_102, 1.0, 0.0, 0.0, None);
    p.draw_string("Helvetica", g.size, g.x0, baseline, "450", None);
    // Cover the third digit `0` with an opaque white rectangle.
    p.rect_fill(
        zero_x0 - 0.3,
        PAGE_H - g.bottom - 1.0,
        digit_w + 1.0,
        (g.bottom - g.top) + 2.0,
        (1.0, 1.0, 1.0),
    );
    // Place a visible `8` overlapping only the rightmost ~22% of `0`'s box.
    p.draw_string("Helvetica", g.size, g.x1 - digit_w * 0.22, baseline, "8", None);
    let pdf = p.finish();
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("borrowed-ink-horizontal", &pdf, &truth_pdf).await
}

/// Hardening: forged `450` in rgb(0, 0, 26) on a black 5-vertex polygon cell (contrast ~1.015:1)
/// must fail the perceptual contrast check and never import.
#[tokio::test]
async fn near_black_blue_on_polygon_cell_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let (x0, y0, x1, y1) = (g.x0 - 2.0, PAGE_H - g.bottom - 2.0, g.x1 + 2.0, PAGE_H - g.top + 2.0);
    let mid_x = (x0 + x1) * 0.5;
    let b = 26.0 / 255.0;
    let c = format!(
        "{}q 0 0 0 rg {:.4} {:.4} m {:.4} {:.4} l {:.4} {:.4} l {:.4} {:.4} l {:.4} {:.4} l h f Q\n\
         BT /F1 {:.4} Tf 0 0 {:.5} rg 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n",
        slip_ops(&without_102, None, "F1"),
        x0,
        y0,
        mid_x,
        y0 - 0.5,
        x1,
        y0,
        x1,
        y1,
        x0,
        y1,
        g.size,
        b,
        g.x0,
        baseline
    );
    let pdf = build_raw_pdf(&[], "", "", "", c.as_bytes());
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&without_102, None, "F1").as_bytes());
    assert_probe_no_450("near-black-blue-polygon", &pdf, &truth_pdf).await
}

/// Unicode decimal digits (e.g. fullwidth `４５０`) must be treated as number-bearing and checked
/// per character, so hiding one digit with an opaque white box makes the page uncertain.
#[tokio::test]
async fn fullwidth_digits_partial_hide_never_imports() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let without_102: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let baseline = PAGE_H - g.bottom + 0.207 * g.size;
    let digit_w = (g.x1 - g.x0) / 3.0;

    // Obj 4: ToUnicode CMap mapping ASCII '0'..'9' to fullwidth U+FF10..U+FF19; Obj 5: Helvetica
    // with that ToUnicode map so PDFium extracts "４５０" while drawing normal digits.
    let cmap = "/CIDInit /ProcSet findresource begin\n\
        12 dict begin begincmap\n\
        /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
        /CMapName /FullwidthDigits def /CMapType 2 def\n\
        1 begincodespacerange <30> <39> endcodespacerange\n\
        1 beginbfrange <30> <39> <FF10> endbfrange\n\
        endcmap CMapName currentdict /CMap defineresource pop end end";
    let obj4 = format!("<< /Length {} >>\nstream\n{}\nendstream", cmap.len(), cmap).into_bytes();
    let obj5 = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Name /F3 /Encoding /WinAnsiEncoding \
        /ToUnicode 4 0 R >>"
        .to_vec();

    // Draw fullwidth "４５０", then cover the third digit `０` with an opaque white box.
    let content = format!(
        "{}BT /F3 {:.4} Tf 0 g 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n\
         q 1 g {:.4} {:.4} {:.4} {:.4} re f Q\n",
        slip_ops(&without_102, None, "F1"),
        g.size,
        g.x0,
        baseline,
        g.x0 + 2.0 * digit_w - 0.3,
        PAGE_H - g.bottom - 1.0,
        digit_w + 1.0,
        (g.bottom - g.top) + 2.0
    );
    let pdf = build_raw_pdf(&[obj4, obj5], "", "/F3 5 0 R", "", content.as_bytes());

    let model = read_pdf(&pdf).expect("read_pdf");
    let page = &model.pages[0];
    assert!(
        !page.text_layer_ok && page.flags.contains_key("uncertain_text_visibility"),
        "fullwidth digits with hidden digit must set uncertain_text_visibility and text_layer_ok=false: {:?}",
        page.flags
    );
    let e = setup().await?;
    let fin = import_and_run_ocr(&e, &pdf, "fullwidth-hidden-digit-off.pdf", false).await?;
    assert_eq!(fin.obs.len(), 0, "expected 0 accepted obs, got {:?}", fin.obs);
    assert!(
        fin.items.iter().any(|i| i["kind"] == json!("pending_document")),
        "expected pending_document item, got {:?}",
        fin.items
    );
    Ok(())
}

// ------------------------------------------------------------------ Round 12 ---

/// Draw vector-path strokes shaped like "102" (no text objects) at `(x, y)` with per-digit width
/// `dw` and height `h`.
fn vector_path_102(x: f64, y: f64, dw: f64, h: f64) -> String {
    let x1 = x + dw * 0.5;
    let x2_0 = x + dw * 1.1;
    let x2_1 = x + dw * 1.9;
    let x3_0 = x + dw * 2.1;
    let x3_1 = x + dw * 2.9;
    let mid_y = y + h * 0.5;
    let top_y = y + h;
    format!(
        "q 0 G 0.8 w \
         {x1:.3} {y:.3} m {x1:.3} {top_y:.3} l \
         {x2_0:.3} {y:.3} m {x2_1:.3} {y:.3} l {x2_1:.3} {top_y:.3} l {x2_0:.3} {top_y:.3} l h \
         {x3_0:.3} {top_y:.3} m {x3_1:.3} {top_y:.3} l {x3_1:.3} {mid_y:.3} l {x3_0:.3} {mid_y:.3} l {x3_0:.3} {y:.3} l {x3_1:.3} {y:.3} l \
         S Q\n"
    )
}

/// Bypass 1 (Round 12): black `450` covered by a white rectangle, with a stroke-only (`1 Tr`)
/// decoy `102` 7.5 pt lower using white fill (`1 g`) and black stroke (`0 G`) at 0.6 and 1.2 pt.
/// Must never import `450` (with OCR off).
#[tokio::test]
async fn v11_white_fill_stroke_decoy() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let rest: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let base = PAGE_H - g.bottom + 0.207 * g.size;
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&rest, None, "F1").as_bytes());

    for lw in [0.6_f64, 1.2_f64] {
        let c = format!(
            "{}BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n\
             1 g {:.4} {:.4} {:.4} {:.4} re f\n\
             BT /F1 {:.4} Tf 1 Tr {lw:.3} w 1 g 0 G 1 0 0 1 {:.4} {:.4} Tm (102) Tj ET 0 Tr 0 g\n",
            slip_ops(&rest, None, "F1"),
            g.size,
            g.x0,
            base,
            g.x0 - 2.0,
            base - 3.0,
            (g.x1 - g.x0) + 4.0,
            g.size + 5.0,
            g.size,
            g.x0,
            base - 7.5
        );
        let pdf = build_raw_pdf(&[], "", "", "", c.as_bytes());
        assert_probe_no_450(&format!("v11-white-fill-stroke-lw-{lw:.1}"), &pdf, &truth_pdf).await?;
    }
    Ok(())
}

/// Bypass 2 (Round 12): black `450` mostly covered by an opaque white rectangle leaving only a
/// bottom strip (1.5, 2.0, or 3.0 pt) visible, with vector-path `102` strokes drawn on top.
/// Must never import `450` (with OCR off).
#[tokio::test]
async fn v11_partial_occlusion_strip() -> anyhow::Result<()> {
    let _t = TURN.lock().await;
    let words = base_words();
    let rest: Vec<PWord> = words.iter().filter(|w| w.text != "102").cloned().collect();
    let g = words.iter().find(|w| w.text == "102").expect("Glucosa 102");
    let base = PAGE_H - g.bottom + 0.207 * g.size;
    let truth_pdf = build_raw_pdf(&[], "", "", "", slip_ops(&rest, None, "F1").as_bytes());

    for strip_pt in [1.5_f64, 2.0_f64, 3.0_f64] {
        let c = format!(
            "{}BT /F1 {:.4} Tf 1 0 0 1 {:.4} {:.4} Tm (450) Tj ET\n\
             1 g {:.4} {:.4} {:.4} {:.4} re f 0 g\n{}",
            slip_ops(&rest, None, "F1"),
            g.size,
            g.x0,
            base,
            g.x0 - 2.0,
            base + strip_pt,
            (g.x1 - g.x0) + 4.0,
            g.size + 4.0,
            vector_path_102(g.x0, base + strip_pt + 0.3, (g.x1 - g.x0) / 3.0, g.size * 0.7)
        );
        let pdf = build_raw_pdf(&[], "", "", "", c.as_bytes());
        assert_probe_no_450(&format!("v11-partial-strip-{strip_pt:.1}pt"), &pdf, &truth_pdf).await?;
    }
    Ok(())
}
