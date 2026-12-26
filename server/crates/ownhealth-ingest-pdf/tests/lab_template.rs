//! The lab template kit: every definition in `fixtures/labtemplates/` must give a fictional bilingual
//! slip that its own template reads row for row. A new definition is tested without a line of Rust.
mod support;

#[path = "support/lab_template.rs"]
mod lab_template;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lab_template::{Bundle, EXPECTED, MANIFEST, SAMPLE, TEMPLATE};
use ownhealth_ingest_pdf::extract::{Extraction, extract_with_templates};
use ownhealth_ingest_pdf::templates::{Template, load_templates, parse_template};
use ownhealth_ingest_pdf::textlayer::read_pdf;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BLANK: &str = include_str!("../../../../fixtures/labtemplates/blank.yaml");

fn definitions() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/labtemplates");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the definitions folder")
        .map(|e| e.expect("a folder entry").path())
        .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let name = p.file_name().expect("a file name").to_string_lossy().into_owned();
            assert!(
                name.ends_with(".yaml"),
                "{name}: only definitions belong in this folder"
            );
            (name, std::fs::read_to_string(&p).expect("a definition"))
        })
        .collect()
}

fn built(definition: &str) -> Bundle {
    lab_template::build(definition).expect("a bundle")
}

fn refusal(definition: &str) -> String {
    match lab_template::build(definition) {
        Ok(_) => panic!("the definition was accepted:\n{definition}"),
        Err(e) => format!("{e:#}"),
    }
}

/// The blank example with one piece of text replaced.
fn changed(from: &str, to: &str) -> String {
    assert_eq!(BLANK.matches(from).count(), 1, "{from}");
    BLANK.replace(from, to)
}

fn json_of(b: &Bundle, name: &str) -> Value {
    serde_json::from_slice(b.file(name)).expect("JSON")
}

fn template_text(b: &Bundle) -> &str {
    std::str::from_utf8(b.file(TEMPLATE)).expect("UTF-8")
}

fn expected_rows(b: &Bundle) -> Vec<Value> {
    json_of(b, EXPECTED)["rows"].as_array().expect("rows").clone()
}

fn read_with_own_template(b: &Bundle) -> Extraction {
    let template = parse_template(template_text(b)).expect("a template");
    let pdf = read_pdf(b.file(SAMPLE)).expect("a readable PDF");
    extract_with_templates(pdf, &[template]).expect("an extraction")
}

/// What a template that ships reads from the sample. A template names a real lab and a sample never
/// does, so the made-up name stands in for the words that must all be on the page.
fn read_with_shipped_template(b: &Bundle, shipped: &Template) -> Extraction {
    let template = Template {
        all_words: parse_template(template_text(b)).expect("a template").all_words,
        ..shipped.clone()
    };
    let pdf = read_pdf(b.file(SAMPLE)).expect("a readable PDF");
    extract_with_templates(pdf, &[template]).expect("an extraction")
}

fn assert_reads_expected(name: &str, b: &Bundle, e: &Extraction) {
    let id = json_of(b, EXPECTED)["id"].clone();
    assert_eq!(json!(e.template.as_ref().map(|t| t.id.as_str())), id, "{name}");
    assert!(e.pending_pages.is_empty() && e.no_table_pages.is_empty(), "{name}");
    assert!(e.pending().is_empty(), "{name}");
    let want = expected_rows(b);
    let got = e.results();
    assert!(!want.is_empty(), "{name}");
    assert_eq!(got.len(), want.len(), "{name}");
    for ((spec, row), want) in got.into_iter().zip(&want) {
        assert_eq!(
            json!(spec.extractor),
            json!(format!("template:{}", id.as_str().unwrap_or("")))
        );
        let got = json!({
            "id": want["id"], "page": row.page_no, "language": want["language"],
            "name": row.text("name"), "value": row.text("value"), "unit": row.text("unit"),
            "ref_range": row.text("ref_range"), "flag": row.text("flag"),
        });
        assert_eq!(&got, want, "{name}");
    }
}

#[test]
fn every_definition_gives_a_passing_fixture() {
    let definitions = definitions();
    assert!(definitions.iter().any(|(name, _)| name == "blank.yaml"));
    let builtin = load_templates().expect("templates");
    let mut ids = BTreeSet::new();
    for (name, raw) in &definitions {
        let b = lab_template::build(raw).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        assert_reads_expected(name, &b, &read_with_own_template(&b));
        let id = json_of(&b, EXPECTED)["id"].as_str().expect("an id").to_string();
        // Once the template ships, it must read the sample too.
        if let Some(shipped) = builtin.iter().find(|t| t.id == id) {
            assert_reads_expected(name, &b, &read_with_shipped_template(&b, shipped));
        }
        assert!(ids.insert(id), "{name}: another definition has this id");
    }
}

/// The sample of a real lab's template prints a made-up lab name, and the template still reads it.
#[test]
fn a_shipped_template_is_checked_without_its_lab_name_in_the_sample() {
    let b = built(BLANK);
    let mut shipped = parse_template(template_text(&b)).expect("a template");
    shipped.all_words = vec!["otro laboratorio".into()];
    assert_reads_expected("blank.yaml", &b, &read_with_shipped_template(&b, &shipped));
}

#[test]
fn the_blank_example_prints_the_same_made_up_report_in_both_languages() {
    let b = built(BLANK);
    let rows = expected_rows(&b);
    assert_eq!(rows.len(), 20);
    let (es, en) = rows.split_at(10);
    assert!(es.iter().all(|r| r["page"] == 1 && r["language"] == "es"));
    assert!(en.iter().all(|r| r["page"] == 2 && r["language"] == "en"));
    assert_eq!(es[0]["name"], "Hemoglobina");
    assert_eq!(en[0]["name"], "Haemoglobin");
    assert_eq!(es[0]["id"], "es-laboratorio-ejemplo-p1-r01");
    assert_eq!(en[9]["id"], "es-laboratorio-ejemplo-p2-r10");
    // One template has one locale, so both pages print the decimal comma.
    assert_eq!(es[0]["ref_range"], "13,5 - 17,5");
    for (a, b) in es.iter().zip(en) {
        for key in ["value", "ref_range", "flag"] {
            assert_eq!(a[key], b[key]);
        }
    }
    assert!(rows.iter().any(|r| r["flag"] != ""), "a flag must be printed: {rows:?}");
    assert!(rows.iter().any(|r| r["flag"] == ""));

    let e = read_with_own_template(&b);
    let text: String = e.pdf.pages.iter().map(|p| p.text(true) + "\n").collect();
    for printed in [
        "Paciente: RIVERA, ALEX",
        "Patient: RIVERA, ALEX",
        "Documento sintético de prueba.",
        "Synthetic document for testing.",
        "Página 1/2",
        "Page 2/2",
    ] {
        assert!(text.contains(printed), "{printed:?} is not in:\n{text}");
    }
}

#[test]
fn a_report_without_a_flag_column_and_with_sections_passes() {
    let raw = changed("sections: false", "sections: true").replace(
        "  - { kind: flag, x: 520, es: Indicador, en: Flag }      # optional\n",
        "",
    );
    let b = built(&raw);
    assert!(!template_text(&b).contains("flag:"));
    assert!(expected_rows(&b).iter().all(|r| r["flag"] == ""));
    assert_reads_expected("no flag column", &b, &read_with_own_template(&b));
}

#[test]
fn two_runs_give_the_same_bytes_and_ids() {
    let (a, b) = (built(BLANK), built(BLANK));
    assert_eq!(a, b);
    // Another lab gets other ids and other values: the comparison above can fail.
    let other = built(&changed("id: es/laboratorio-ejemplo", "id: es/laboratorio-inventado"));
    assert_ne!(a.file(SAMPLE), other.file(SAMPLE));
    assert_ne!(expected_rows(&a)[0]["id"], expected_rows(&other)[0]["id"]);
}

#[test]
fn the_bundle_lists_its_files_and_holds_only_generated_content() {
    let canary = "NOTE-TO-SELF-CANARY";
    let raw = format!("# {canary}\n{BLANK}");
    let b = built(&raw);
    let dir = tempfile::tempdir().expect("a folder");
    let out = dir.path().join("kit");
    lab_template::write(&b, &out).expect("written");
    // A second run may replace its own files.
    lab_template::write(&b, &out).expect("written again");

    let on_disk: BTreeSet<String> = std::fs::read_dir(&out)
        .expect("the bundle")
        .map(|e| e.expect("an entry").file_name().to_string_lossy().into_owned())
        .collect();
    let manifest = json_of(&b, MANIFEST);
    assert_eq!(manifest["synthetic"], true);
    let files = manifest["files"].as_array().expect("files");
    let mut listed: BTreeSet<String> = BTreeSet::from([manifest["manifest"].as_str().expect("its name").to_string()]);
    for f in files {
        let name = f["name"].as_str().expect("a name");
        let bytes = std::fs::read(out.join(name)).expect("a listed file");
        assert_eq!(f["sha256"], hex::encode(Sha256::digest(&bytes)), "{name}");
        listed.insert(name.to_string());
    }
    assert_eq!(on_disk, listed);
    assert_eq!(
        on_disk,
        BTreeSet::from([TEMPLATE, SAMPLE, EXPECTED, MANIFEST].map(String::from))
    );
    for name in &on_disk {
        let bytes = std::fs::read(out.join(name)).expect("a file");
        assert!(!String::from_utf8_lossy(&bytes).contains(canary), "{name}");
    }

    // A folder that holds anything else is left alone.
    let taken = dir.path().join("taken");
    std::fs::create_dir(&taken).expect("a folder");
    std::fs::write(taken.join("sample.pdf"), "someone's file").expect("a file");
    let err = lab_template::write(&b, &taken).expect_err("a folder in use");
    assert!(format!("{err:#}").contains("is not empty"), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(taken.join("sample.pdf")).expect("the file"),
        "someone's file"
    );
}

#[test]
fn an_unknown_field_is_refused_by_name() {
    for (raw, field) in [
        (format!("{BLANK}patient: Alex Rivera\n"), "`patient`"),
        (changed("sections: false", "margin: 4\n  sections: false"), "`margin`"),
        (changed("x: 250,", "x: 250, sample: 13,"), "`sample`"),
        (changed("kind: unit", "kind: price"), "`price`"),
        (changed("[es, en]", "[es, xx]"), "`xx`"),
        (changed("  - ferritin", "  - moon_dust"), "`moon_dust`"),
    ] {
        let err = refusal(&raw);
        assert!(err.contains("unknown") && err.contains(field), "{field}: {err}");
    }
}

#[test]
fn a_definition_that_cannot_make_a_table_is_refused() {
    for (raw, why) in [
        (changed("[es, en]", "[es]"), "both es and en"),
        (changed("[es, en]", "[es, es]"), "both es and en"),
        (changed("kind: unit", "kind: flag"), "exactly one unit column"),
        (changed("en: Units", "en: \"\""), "header"),
        (changed("en: Units", "en: \"13.5\""), "header"),
        (changed("x: 320", "x: 900"), "x must be"),
        (changed("font_size: 9 ", "font_size: 90 "), "font_size"),
        (changed("row_height: 15", "row_height: 90"), "row_height"),
        (
            changed("row_height: 15", "row_height: 40").replace(
                "  - ferritin\n",
                "  - ferritin\n  - alt\n  - ast\n  - ggt\n  - alp\n  - sodium\n  - potassium\n  - calcium\n",
            ),
            "runs off the page",
        ),
        (changed("  - ferritin", "  - glucose"), "listed twice"),
        (changed("id: es/laboratorio-ejemplo", "id: ES/Ejemplo"), "id must be"),
        (changed("id: es/laboratorio-ejemplo", "id: 99/ejemplo"), "id must be"),
        // the unit and range columns are printed over each other
        (changed("x: 400", "x: 322"), "does not read back"),
    ] {
        let err = refusal(&raw);
        assert!(err.contains(why), "{why}: {err}");
    }
}

#[test]
fn a_definition_that_points_to_a_report_is_refused() {
    // A slash inside a printed header is not a path.
    built(&changed("es: Unidades", "es: Unid./Uds."));
    built(&changed("es: Unidades", "es: Unid. / Uds."));
    if let Err(e) = lab_template::build(&changed("es: Indicador", "es: +/-")) {
        assert!(!format!("{e:#}").contains("never an existing report"), "{e:#}");
    }
    for raw in [
        format!("{BLANK}report: /home/alex/informe.pdf\n"),
        format!("{BLANK}source: {{ file: ../slips/scan.JPG }}\n"),
        changed("lab: Laboratorio Ejemplo", "lab: informe.pdf"),
        changed("lab: Laboratorio Ejemplo", "lab: 'informe.pdf,'"),
        changed("lab: Laboratorio Ejemplo", "lab: Laboratorio (informe.pdf)"),
        changed("lab: Laboratorio Ejemplo", "lab: Laboratorio /home/alex/informe"),
        changed("lab: Laboratorio Ejemplo", "lab: https://lab.example/report"),
        changed("lab: Laboratorio Ejemplo", "lab: '~/Documents/informe'"),
        changed("lab: Laboratorio Ejemplo", "lab: 'C:\\slips\\informe'"),
        changed("lab: Laboratorio Ejemplo", "lab: !include informe.pdf"),
    ] {
        let err = refusal(&raw);
        assert!(err.contains("never an existing report"), "{err}");
    }
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("renamed.yaml");
    for report in [
        &b"%PDF-1.7\nnot a definition"[..],
        &b"\xef\xbb\xbf\n%PDF-1.7\nnot a definition"[..],
        &b"\x89PNG\r\n\x1a\n"[..],
    ] {
        std::fs::write(&path, report).expect("a file");
        let err = lab_template::read_definition(&path).expect_err("a report is not a definition");
        assert!(format!("{err:#}").contains("never an existing report"), "{err:#}");
    }
    std::fs::write(&path, BLANK).expect("a file");
    assert_eq!(lab_template::read_definition(&path).expect("a definition"), BLANK);
}

#[test]
fn the_command_takes_a_definition_and_a_folder_and_nothing_else() {
    let args = |a: &[&str]| lab_template::arguments(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(
        args(&["lab.yaml", "out"]).expect("two arguments"),
        (PathBuf::from("lab.yaml"), PathBuf::from("out"))
    );
    let refused: [&[&str]; 5] = [
        &[],
        &["lab.yaml"],
        &["lab.yaml", "out", "report.pdf"],
        &["--report", "report.pdf"],
        &["report.pdf", "out"],
    ];
    for bad in refused {
        let err = args(bad).expect_err("refused");
        assert!(
            format!("{err:#}").contains("usage: lab_template DEFINITION.yaml OUTDIR"),
            "{err:#}"
        );
    }
}
