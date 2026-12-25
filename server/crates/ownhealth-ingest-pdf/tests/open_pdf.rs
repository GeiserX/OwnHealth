//! `OpenPdf`: one open document renders every page, as a PNG or as plain pixels, exactly as a document
//! opened for that page alone.
//! The reference below is the render as it was when every page opened the file, kept here on purpose:
//! `render_page_png` shares its code with `OpenPdf`, so comparing only those two would miss a change
//! made to both.
#[path = "support/sized_pages.rs"]
mod sized_pages;

use ownhealth_core::Error;
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_ingest_pdf::pages::{MAX_RENDER_PIXELS, OpenPdf, render_page_png};
use pdfium_render::prelude::*;

/// RGB pixels, width and height.
type Pixels = (Vec<u8>, u32, u32);

fn reference(pdf: &[u8], page_no: i32, scale: f64) -> anyhow::Result<Pixels> {
    let doc = ownhealth_ingest_pdf::pdfium::pdfium()?.load_pdf_from_byte_slice(pdf, None)?;
    let page = doc.pages().get(page_no - 1)?;
    let (pw, ph) = (f64::from(page.width().value), f64::from(page.height().value));
    let scale = if scale.is_nan() { 0.5 } else { scale.clamp(0.5, 4.0) };
    let (mut w, mut h) = ((pw * scale).ceil(), (ph * scale).ceil());
    if w * h > MAX_RENDER_PIXELS {
        let k = scale * (MAX_RENDER_PIXELS / (w * h)).sqrt();
        (w, h) = ((pw * k).floor().max(1.0), (ph * k).floor().max(1.0));
    }
    let cfg = PdfRenderConfig::new()
        .set_target_width(w as i32)
        .set_target_height(h as i32);
    let bitmap = page.render_with_config(&cfg)?;
    let mut rgb = Vec::new();
    for px in bitmap.as_rgba_bytes().as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    Ok((rgb, u32::try_from(bitmap.width())?, u32::try_from(bitmap.height())?))
}

fn decoded(png: &[u8]) -> anyhow::Result<Pixels> {
    let img = image::load_from_memory(png)?.to_rgb8();
    let (w, h) = img.dimensions();
    Ok((img.into_raw(), w, h))
}

/// Equal sizes and pixels, without printing megabytes when they differ.
fn assert_same(got: &Pixels, want: &Pixels, what: &str) {
    assert_eq!((got.1, got.2), (want.1, want.2), "{what}: size");
    assert_eq!(got.0.len(), want.0.len(), "{what}: bytes");
    let first = got.0.iter().zip(&want.0).position(|(a, b)| a != b);
    assert_eq!(first, None, "{what}: first differing byte");
}

fn stored(pdf: &[u8]) -> anyhow::Result<(tempfile::TempDir, BlobStore, String)> {
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let sha = blobs.put_bytes(BlobOwner::Reference, pdf)?;
    Ok((dir, blobs, sha))
}

/// Upright, turned by each quarter, and with a fractional size.
const PAGES: &[Option<(f64, f64, i32)>] = &[
    Some((200.0, 300.0, 0)),
    Some((200.0, 300.0, 90)),
    Some((200.0, 300.0, 180)),
    Some((200.0, 300.0, 270)),
    Some((151.3, 97.7, 0)),
];

#[test]
fn an_open_pdf_renders_each_page_as_a_document_opened_for_it_did() -> anyhow::Result<()> {
    let pdf = sized_pages::pdf(PAGES);
    let (_dir, blobs, sha) = stored(&pdf)?;
    let open = OpenPdf::open(&blobs, BlobOwner::Reference, &sha)?;
    // the OCR resolution, one between, and both clamps
    for scale in [200.0 / 72.0, 1.0, 9.0, f64::NAN] {
        // forwards, then the first page again after the others
        for page_no in [1, 2, 3, 4, 5, 1] {
            let what = format!("page {page_no} at {scale}");
            let want = reference(&pdf, page_no, scale)?;
            assert!(want.0.iter().any(|b| *b != 255), "{what}: a blank page proves nothing");
            assert_same(&decoded(&open.render_png(page_no, scale)?)?, &want, &what);
            assert_same(
                &open.render_rgb(page_no, scale)?,
                &want,
                &format!("{what}, without a PNG"),
            );
            let alone = render_page_png(&blobs, BlobOwner::Reference, &sha, page_no, scale)?;
            assert_same(&decoded(&alone)?, &want, &format!("{what}, on its own"));
        }
    }
    // a page turned a quarter is as wide as it was tall
    let size = |page_no: i32| -> anyhow::Result<(u32, u32)> {
        let (_, w, h) = decoded(&open.render_png(page_no, 1.0)?)?;
        Ok((w, h))
    };
    assert_eq!((size(1)?, size(2)?), ((200, 300), (300, 200)));
    Ok(())
}

#[test]
fn a_page_over_the_pixel_cap_is_scaled_down_as_before() -> anyhow::Result<()> {
    let pdf = sized_pages::pdf(&[Some((14_400.0, 900.0, 0))]);
    let (_dir, blobs, sha) = stored(&pdf)?;
    let open = OpenPdf::open(&blobs, BlobOwner::Reference, &sha)?;
    let scale = 200.0 / 72.0;
    let want = reference(&pdf, 1, scale)?;
    assert!(f64::from(want.1) * f64::from(want.2) <= MAX_RENDER_PIXELS);
    assert!(want.1 < 40_000, "the cap did not apply: {} wide", want.1);
    assert_same(&decoded(&open.render_png(1, scale)?)?, &want, "the capped page");
    assert_same(&open.render_rgb(1, scale)?, &want, "the capped page, without a PNG");
    Ok(())
}

#[test]
fn a_bad_page_fails_with_the_same_reason_and_the_pages_after_it_still_render() -> anyhow::Result<()> {
    let page = Some((200.0, 300.0, 0));
    let pdf = sized_pages::pdf(&[page, None, page]);
    let (_dir, blobs, sha) = stored(&pdf)?;
    let open = OpenPdf::open(&blobs, BlobOwner::Reference, &sha)?;
    for page_no in [0, -1, 4, i32::MAX] {
        for e in [open.render_png(page_no, 1.0).err(), open.render_rgb(page_no, 1.0).err()] {
            assert!(
                matches!(&e, Some(Error::NotFound(m)) if *m == format!("page {page_no} out of range")),
                "page {page_no}: {e:?}"
            );
        }
    }
    let reason = |r: ownhealth_core::Result<Vec<u8>>| r.err().map(|e| e.to_string());
    let alone = reason(render_page_png(&blobs, BlobOwner::Reference, &sha, 2, 1.0));
    assert!(alone.is_some(), "page 2 is missing from the file");
    assert_eq!(reason(open.render_png(2, 1.0)), alone);
    assert_eq!(reason(open.render_rgb(2, 1.0).map(|(rgb, _, _)| rgb)), alone);
    for page_no in [1, 3] {
        let got = decoded(&open.render_png(page_no, 1.0)?)?;
        assert_same(&got, &reference(&pdf, page_no, 1.0)?, &format!("page {page_no}"));
    }
    Ok(())
}

#[test]
fn a_file_that_is_no_pdf_or_is_not_stored_does_not_open() -> anyhow::Result<()> {
    let (_dir, blobs, text) = stored(b"not a PDF")?;
    let open = |sha: &str| OpenPdf::open(&blobs, BlobOwner::Reference, sha).err();
    let e = open(&text);
    assert!(
        matches!(&e, Some(Error::Other(m)) if m.to_string().starts_with("unreadable PDF")),
        "{e:?}"
    );
    let missing = open(&"0".repeat(64));
    assert!(missing.is_some(), "a missing file opened");
    Ok(())
}
