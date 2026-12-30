//! How long the pages of a scanned PDF take to become the pixels OCR reads, and the memory it takes,
//! per way of rendering them. No engine, models or database: only the render, on synthetic scans of
//! LabNorte slips at 200 dpi, stored as a scanner writes them (one JPEG per page).
//!
//! ```sh
//! cargo run --release -p ownhealth-ocr --example render_bench
//! cargo run --release -p ownhealth-ocr --example render_bench -- --pages 50 --repeats 7
//! ```
//!
//! Each way runs in a process of its own, one after the other, so its peak memory is its own (`VmHWM`,
//! Linux only; elsewhere the column says n/a). The time is the median over the repeats of one whole
//! document, after one warm-up. The ways must hand over the same pixels, or the run fails. The store
//! is a plain one: a deployment also decrypts the file each time it reads it, which is not measured.
#[path = "../tests/eval/mod.rs"]
mod eval;
#[path = "../../ownhealth-ingest-pdf/tests/support/mod.rs"]
mod support;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ownhealth_core::blobs::{BlobOwner, BlobStore, sha256_of};
use ownhealth_ingest_pdf::pages::{OpenPdf, render_page_png};
use ownhealth_ocr::OCR_DPI;

/// `per-page` is how the job rendered before: the file read and opened for each page, and the page
/// encoded as a PNG and decoded again. `open-once` opens the file once and keeps the PNG; `direct`, what
/// the job does, also leaves out the PNG.
const WAYS: &[&str] = &["per-page", "open-once", "direct"];

/// The targets on the longest document: at most this share of the `per-page` time, and on every
/// document at most this share of its peak memory.
const MAX_TIME: f64 = 0.80;
const MAX_PEAK: f64 = 1.10;

const SCALE: f64 = OCR_DPI / 72.0;

type Pixels = (Vec<u8>, u32, u32);

fn decoded(png: &[u8]) -> anyhow::Result<Pixels> {
    let rgb = image::load_from_memory(png)?.to_rgb8();
    let (w, h) = rgb.dimensions();
    Ok((rgb.into_raw(), w, h))
}

/// Render every page `way`, hand each to `sink`, and return the time without the sink.
fn render(
    way: &str,
    blobs: &BlobStore,
    sha: &str,
    pages: i32,
    mut sink: impl FnMut(&Pixels),
) -> anyhow::Result<Duration> {
    let started = Instant::now();
    let open = match way {
        "per-page" => None,
        "open-once" | "direct" => Some(OpenPdf::open(blobs, BlobOwner::Reference, sha)?),
        other => anyhow::bail!("unknown way {other:?}"),
    };
    let mut spent = started.elapsed();
    for page_no in 1..=pages {
        let started = Instant::now();
        let page = match &open {
            None => decoded(&render_page_png(blobs, BlobOwner::Reference, sha, page_no, SCALE)?)?,
            Some(pdf) if way == "direct" => pdf.render_rgb(page_no, SCALE)?,
            Some(pdf) => decoded(&pdf.render_png(page_no, SCALE)?)?,
        };
        spent += started.elapsed();
        sink(&page);
    }
    let started = Instant::now();
    drop(open);
    Ok(spent + started.elapsed())
}

/// The most memory this process has held, in KiB.
fn peak_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    line.trim().trim_end_matches("kB").trim().parse().ok()
}

/// One way in its own process: prints the median seconds, the peak KiB (or `-`) and a checksum of the
/// pixels.
fn child(way: &str, store: &Path, sha: &str, pages: i32, repeats: usize) -> anyhow::Result<()> {
    let blobs = BlobStore::new(store)?;
    let mut sum = 0xcbf2_9ce4_8422_2325_u64;
    // the warm-up, checked: FNV-1a over the sizes and the pixels
    render(way, &blobs, sha, pages, |(rgb, w, h)| {
        let size = w.to_le_bytes().into_iter().chain(h.to_le_bytes());
        for b in size.chain(rgb.iter().copied()) {
            sum = (sum ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
    })?;
    let mut times = Vec::new();
    for _ in 0..repeats {
        let spent = render(way, &blobs, sha, pages, |page| {
            std::hint::black_box(page);
        })?;
        times.push(spent.as_secs_f64());
    }
    times.sort_by(f64::total_cmp);
    let median = (times[(times.len() - 1) / 2] + times[times.len() / 2]) / 2.0;
    let peak = peak_kib().map_or("-".to_string(), |k| k.to_string());
    println!("{median} {peak} {sum:016x}");
    Ok(())
}

/// The three pages of the LabNorte report as scans, each one JPEG.
fn scans() -> anyhow::Result<Vec<(u32, u32, Vec<u8>)>> {
    let (slip, _) = support::generate::render(&support::generate::labnorte_3p(), None);
    let mut out = Vec::new();
    for (i, page) in eval::render_pages(&slip, OCR_DPI).iter().enumerate() {
        let scan = eval::degrade(page, "scan", &format!("render-bench-p{}", i + 1));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&scan)?;
        out.push((scan.width(), scan.height(), jpeg));
    }
    Ok(out)
}

/// An image-only A4 PDF of `pages` pages that go through `scans` in turn, each page with its own copy.
fn scanned_pdf(scans: &[(u32, u32, Vec<u8>)], pages: usize) -> Vec<u8> {
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + 3 * i)).collect();
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Count {pages} /Kids [ {} ] >>", kids.join(" ")).into_bytes(),
    ];
    let content = "q 595 0 0 842 0 0 cm /Im0 Do Q\n";
    for (i, (w, h, jpeg)) in scans.iter().cycle().take(pages).enumerate() {
        let n = 3 + 3 * i;
        objs.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 595 842 ] /Contents {} 0 R \
                 /Resources << /XObject << /Im0 {} 0 R >> >> >>",
                n + 1,
                n + 2
            )
            .into_bytes(),
        );
        objs.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()).into_bytes());
        let mut image = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            jpeg.len()
        )
        .into_bytes();
        image.extend(jpeg);
        image.extend(b"\nendstream");
        objs.push(image);
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).bytes());
        out.extend(o);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).bytes());
    for o in &offsets {
        out.extend(format!("{o:010} 00000 n \n").bytes());
    }
    let size = offsets.len() + 1;
    out.extend(format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes());
    out
}

struct Measured {
    seconds: f64,
    peak_kib: Option<f64>,
    pixels: String,
}

/// Run one way in a process of its own.
fn measure(way: &str, store: &Path, sha: &str, pages: usize, repeats: usize) -> anyhow::Result<Measured> {
    let out = Command::new(std::env::current_exe()?)
        .arg("--child")
        .arg(way)
        .arg(store)
        .args([sha, &pages.to_string(), &repeats.to_string()])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "{way} on {pages} pages failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [seconds, peak, pixels] = fields[..] else {
        anyhow::bail!("{way} on {pages} pages answered {line:?}");
    };
    Ok(Measured {
        seconds: seconds.parse()?,
        peak_kib: peak.parse().ok(),
        pixels: pixels.into(),
    })
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, way, store, sha, pages, repeats] = &args[..]
        && flag == "--child"
    {
        return child(way, Path::new(store), sha, pages.parse()?, repeats.parse()?);
    }
    let (mut sizes, mut repeats) = (vec![1usize, 10, 50], 3usize);
    for pair in args.chunks(2) {
        match pair {
            [k, v] if k == "--pages" => sizes = v.split(',').map(str::parse::<usize>).collect::<Result<_, _>>()?,
            [k, v] if k == "--repeats" => repeats = v.parse()?,
            _ => anyhow::bail!("usage: render_bench [--pages 1,10,50] [--repeats 3]"),
        }
    }
    anyhow::ensure!(
        repeats > 0 && !sizes.is_empty() && !sizes.contains(&0),
        "at least one page and one repeat"
    );
    let longest = sizes.iter().copied().max().unwrap_or_default();
    let scans = scans()?;
    println!("| Pages | PDF MB | Way | Median s | of per-page | Peak MiB | of per-page | Targets |");
    println!("|---|---|---|---|---|---|---|---|");
    for pages in sizes {
        let dir = tempfile::tempdir()?;
        // laid down where a plain store looks for it: the ways only read it
        BlobStore::new(dir.path())?;
        let pdf = scanned_pdf(&scans, pages);
        let sha = sha256_of(&pdf);
        let folder = dir.path().join("sha256").join(&sha[..2]).join(&sha[2..4]);
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join(&sha), &pdf)?;
        let mb = pdf.len() as f64 / 1e6;
        drop(pdf);
        let mut base: Option<Measured> = None;
        for way in WAYS {
            let m = measure(way, dir.path(), &sha, pages, repeats)?;
            let b = base.as_ref().unwrap_or(&m);
            anyhow::ensure!(
                m.pixels == b.pixels,
                "{way} on {pages} pages gives other pixels than {}",
                WAYS[0]
            );
            let time = m.seconds / b.seconds;
            let peak = m.peak_kib.zip(b.peak_kib).map(|(p, q)| p / q);
            let targets = if base.is_none() {
                "baseline"
            } else if peak.is_none() {
                "peak not measured"
            } else if peak.is_some_and(|p| p > MAX_PEAK) {
                "peak missed"
            } else if pages == longest && time > MAX_TIME {
                "time missed"
            } else {
                "met"
            };
            let percent = |r: Option<f64>| r.map_or("n/a".to_string(), |r| format!("{:.0}%", r * 100.0));
            println!(
                "| {pages} | {mb:.1} | {way} | {:.3} | {} | {} | {} | {targets} |",
                m.seconds,
                percent(Some(time)),
                m.peak_kib.map_or("n/a".to_string(), |k| format!("{:.0}", k / 1024.0)),
                percent(peak),
            );
            if base.is_none() {
                base = Some(m);
            }
        }
    }
    Ok(())
}
