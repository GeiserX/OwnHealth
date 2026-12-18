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
