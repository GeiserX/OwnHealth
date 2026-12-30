//! A synthetic PDF with one page per entry, each with its own size and rotation, for the render tests.
//! Used on its own (`#[path]`), also by the unit tests of `ownhealth-ocr`.

/// `(width, height, rotate)` in points and degrees per page; `None` is a page whose object is missing
/// from the file. Each page holds an opaque and a half-transparent rectangle near different corners and
/// a line of text, so a turned, mirrored or recoloured render differs.
pub fn pdf(pages: &[Option<(f64, f64, i32)>]) -> Vec<u8> {
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        Vec::new(), // the page tree, once the page numbers are known
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /ExtGState /ca 0.5 >>".to_vec(),
    ];
    let mut kids = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let Some((w, h, rotate)) = page else {
            kids.push("9999 0 R".to_string());
            continue;
        };
        let content = format!(
            "0.8 0.1 0.2 rg 5 5 {:.2} {:.2} re f\nq /G1 gs 0.1 0.3 0.9 rg {:.2} {:.2} {:.2} {:.2} re f Q\n\
             0 g BT /F1 12 Tf 10 {:.2} Td (LabNorte {}) Tj ET\n",
            w / 3.0,
            h / 4.0,
            w / 4.0,
            h / 5.0,
            w / 2.0,
            h / 3.0,
            h - 20.0,
            i + 1
        );
        let n = objs.len() + 1;
        kids.push(format!("{n} 0 R"));
        objs.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 {w} {h} ] /Rotate {rotate} /Contents {} 0 R \
                 /Resources << /Font << /F1 3 0 R >> /ExtGState << /G1 4 0 R >> >> >>",
                n + 1
            )
            .into_bytes(),
        );
        objs.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()).into_bytes());
    }
    objs[1] = format!("<< /Type /Pages /Count {} /Kids [ {} ] >>", kids.len(), kids.join(" ")).into_bytes();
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
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .bytes(),
    );
    out
}
