//! The lab template kit: a small field definition in, an entirely fictional bilingual slip, its
//! expected rows and its template out. Shared by `examples/lab_template.rs` and `tests/lab_template.rs`.
//!
//! It reads the definition and nothing else. A definition says how a report looks (header words, column
//! positions, which analytes) and has no field for a person, a date, a result or a file, so nothing from
//! a real report can reach the bundle through it. The person is the synthetic Alex Rivera, and the
//! values are drawn from the template id: the same definition always gives the same bytes and ids.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use ownhealth_ingest_pdf::afm;
use ownhealth_ingest_pdf::extract::extract_with_templates;
use ownhealth_ingest_pdf::templates::parse_template;
use ownhealth_ingest_pdf::textlayer::read_pdf;
use serde::Deserialize;
use serde_json::{Value, json};
use serde_yaml::Value as Yaml;
use sha2::{Digest, Sha256};

use crate::support::catalog::ANALYTES;
use crate::support::generate::{Layout, render_pages};
use crate::support::pdf::PAGE_H;

pub const TEMPLATE: &str = "template.yaml";
pub const SAMPLE: &str = "sample.pdf";
pub const EXPECTED: &str = "expected.json";
pub const MANIFEST: &str = "bundle.json";

const ONLY_A_DEFINITION: &str = "the kit reads a field definition, never an existing report";

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lang {
    Es,
    En,
}

impl Lang {
    fn code(self) -> &'static str {
        match self {
            Lang::Es => "es",
            Lang::En => "en",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Name,
    Value,
    Unit,
    RefRange,
    Flag,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Name => "name",
            Kind::Value => "value",
            Kind::Unit => "unit",
            Kind::RefRange => "ref_range",
            Kind::Flag => "flag",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Column {
    kind: Kind,
    x: f64,
    es: String,
    en: String,
}

impl Column {
    fn header(&self, lang: Lang) -> &str {
        match lang {
            Lang::Es => &self.es,
            Lang::En => &self.en,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageLayout {
    font_size: f64,
    row_height: f64,
    sections: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    id: String,
    lab: String,
    languages: Vec<Lang>,
    layout: PageLayout,
    columns: Vec<Column>,
    analytes: Vec<String>,
}

/// The files of one contribution, in the order they are written.
#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    pub files: Vec<(&'static str, Vec<u8>)>,
}

impl Bundle {
    pub fn file(&self, name: &str) -> &[u8] {
        self.files
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(&[], |(_, bytes)| bytes.as_slice())
    }
}

/// The command line: the definition and the folder to write. There are no options.
pub fn arguments(args: &[String]) -> Result<(PathBuf, PathBuf)> {
    match args {
        [definition, out] if definition.ends_with(".yaml") && !out.starts_with('-') => {
            Ok((definition.into(), out.into()))
        }
        _ => bail!("usage: lab_template DEFINITION.yaml OUTDIR\n{ONLY_A_DEFINITION}"),
    }
}

pub fn read_definition(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.trim_start_matches('\u{feff}').trim_start().starts_with("%PDF") => Ok(text),
        _ => bail!("{} is not a definition: {ONLY_A_DEFINITION}", path.display()),
    }
}

/// A path, an address or a file name of a kind that can hold a report.
fn points_to_a_file(s: &str) -> bool {
    const REPORTS: [&str; 14] = [
        ".pdf", ".png", ".jpg", ".jpeg", ".tif", ".tiff", ".heic", ".doc", ".docx", ".csv", ".json", ".xml", ".html",
        ".txt",
    ];
    let s = s.trim().to_lowercase();
    s.contains("://")
        || s.contains('\\')
        || s.split_whitespace().any(|w| {
            let w = w.trim_start_matches(|c: char| !c.is_alphanumeric() && !"/~.".contains(c));
            let name = w.trim_end_matches(|c: char| !c.is_alphanumeric());
            // "/" between two words and "+/-" are no paths
            w.chars().any(char::is_alphanumeric) && ["/", "~", "./", "../", "file:"].iter().any(|p| w.starts_with(p))
                || REPORTS.iter().any(|e| name.ends_with(e))
        })
}

fn refuse_files(v: &Yaml) -> Result<()> {
    match v {
        Yaml::String(s) if points_to_a_file(s) => {
            bail!("the definition points to a file or an address ({s:?}): {ONLY_A_DEFINITION}")
        }
        Yaml::Sequence(items) => items.iter().try_for_each(refuse_files),
        Yaml::Mapping(m) => m
            .iter()
            .try_for_each(|(k, v)| refuse_files(k).and_then(|()| refuse_files(v))),
        Yaml::Tagged(t) => refuse_files(&t.value),
        _ => Ok(()),
    }
}

/// Printed words: no digits, so no result, date or number of a person fits, and only characters the
/// sample's font can print.
fn check_words(what: &str, s: &str) -> Result<()> {
    ensure!(
        !s.trim().is_empty()
            && s.chars().count() <= 60
            && !s
                .chars()
                .any(|c| c.is_control() || c.is_numeric() || afm::cp1252(c).is_none()),
        "{what} {s:?} must be 1 to 60 printed characters without digits"
    );
    Ok(())
}

fn parse(raw: &str) -> Result<Definition> {
    let fields: Yaml = serde_yaml::from_str(raw).context("the definition is not YAML")?;
    refuse_files(&fields)?;
    let d: Definition = serde_yaml::from_str(raw).context("the definition does not fit the kit")?;
    let id_part = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    ensure!(
        d.id.split_once('/').is_some_and(|(country, lab)| {
            country.len() == 2
                && country.chars().all(|c| c.is_ascii_lowercase())
                && id_part(lab)
                && !lab.starts_with('-')
                && !lab.ends_with('-')
        }),
        "id must be <country>/<lab>: two lowercase letters, then lowercase letters, digits and hyphens, such as \
         es/laboratorio-ejemplo"
    );
    check_words("lab", &d.lab)?;
    ensure!(
        d.languages.len() == 2 && d.languages.contains(&Lang::Es) && d.languages.contains(&Lang::En),
        "languages must list both es and en, each once"
    );
    ensure!(
        (6.0..=12.0).contains(&d.layout.font_size),
        "font_size must be 6 to 12 points"
    );
    ensure!(
        (d.layout.font_size + 2.0..=40.0).contains(&d.layout.row_height),
        "row_height must be at least font_size + 2 and at most 40 points"
    );
    let count = |kind: Kind| d.columns.iter().filter(|c| c.kind == kind).count();
    for kind in [Kind::Name, Kind::Value, Kind::Unit, Kind::RefRange] {
        ensure!(count(kind) == 1, "columns must have exactly one {} column", kind.key());
    }
    ensure!(count(Kind::Flag) <= 1, "columns can have only one flag column");
    for c in &d.columns {
        ensure!(
            (20.0..=560.0).contains(&c.x),
            "{}: x must be 20 to 560 points",
            c.kind.key()
        );
        for lang in [Lang::Es, Lang::En] {
            check_words(
                &format!("the {} header of {}", lang.code(), c.kind.key()),
                c.header(lang),
            )?;
        }
    }
    Ok(d)
}

fn analyte_keys(d: &Definition) -> Result<Vec<&'static str>> {
    let mut keys = Vec::new();
    for wanted in &d.analytes {
        let Some(a) = ANALYTES.iter().find(|a| a.key == wanted) else {
            let known: Vec<&str> = ANALYTES.iter().map(|a| a.key).collect();
            bail!("unknown analyte `{wanted}`, expected one of {}", known.join(", "));
        };
        ensure!(!keys.contains(&a.key), "analyte {wanted} is listed twice");
        keys.push(a.key);
    }
    ensure!(!keys.is_empty(), "analytes must list at least one test");
    Ok(keys)
}

/// The sample and its printed rows. With a flag column, the first draw that flags a row is taken.
fn draw(d: &Definition, slug: &str) -> Result<(Vec<u8>, Vec<Value>)> {
    let analytes = analyte_keys(d)?;
    let digest = Sha256::digest(d.id.as_bytes());
    let first_seed = u64::from(u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]));
    let flags = d.columns.iter().any(|c| c.kind == Kind::Flag);
    for seed in first_seed..first_seed + 200 {
        let pages: Vec<Layout> = d
            .languages
            .iter()
            .map(|lang| Layout {
                lab: d.lab.clone(),
                columns: d.columns.iter().map(|c| c.kind.key()).collect(),
                xs: d.columns.iter().map(|c| c.x).collect(),
                flag_style: if flags { "letter" } else { "none" },
                size: d.layout.font_size,
                pitch: d.layout.row_height,
                sections: d.layout.sections,
                analytes: analytes.clone(),
                sample: format!("SYN-{}", hex::encode_upper(&digest[..4])),
                seed,
                header_words: d
                    .columns
                    .iter()
                    .map(|c| (c.kind.key(), c.header(*lang).to_string()))
                    .collect(),
                numbers: d.languages[0].code(),
                ..Layout::new(slug, lang.code())
            })
            .collect();
        let (pdf, rows) = render_pages(&pages);
        if !flags || rows.iter().any(|r| r["flag"] != "") {
            return Ok((pdf, rows));
        }
    }
    bail!("no row of the sample gets a flag: list more numeric analytes or drop the flag column")
}

fn template(d: &Definition) -> Result<String> {
    let headers = |c: &Column| {
        let mut words: Vec<String> = d.languages.iter().map(|l| c.header(*l).trim().to_lowercase()).collect();
        words.dedup();
        words
    };
    let columns: serde_json::Map<String, Value> = d
        .columns
        .iter()
        .map(|c| (c.kind.key().to_string(), json!(headers(c))))
        .collect();
    // The first language's headers identify the report, so a one-language report still matches.
    let any: Vec<String> = d
        .columns
        .iter()
        .map(|c| c.header(d.languages[0]).trim().to_lowercase())
        .collect();
    let yaml = serde_yaml::to_string(&json!({
        "id": d.id,
        "version": "1",
        "provider_name": d.lab,
        "locale": d.languages[0].code(),
        "fingerprint": {"all": [d.lab.trim().to_lowercase()], "any": any},
        "columns": columns,
        "flag_tokens": ["H", "L"],
    }))?;
    Ok(format!(
        "# Generated by the lab template kit. Anchors only: no values, no patient block.\n{yaml}"
    ))
}

/// What the importer reads from the sample with its own template, as `expected.json` writes a row.
fn read_back(pdf: &[u8], template: &str) -> Result<Vec<Value>> {
    let e = extract_with_templates(read_pdf(pdf)?, &[parse_template(template)?])?;
    ensure!(e.template.is_some(), "its own template does not recognise it");
    Ok(e.results()
        .iter()
        .map(|(_, r)| {
            json!({
                "page": r.page_no, "name": r.text("name"), "value": r.text("value"), "unit": r.text("unit"),
                "ref_range": r.text("ref_range"), "flag": r.text("flag"),
            })
        })
        .collect())
}

fn pretty(v: &Value) -> Result<Vec<u8>> {
    Ok((serde_json::to_string_pretty(v)? + "\n").into_bytes())
}

pub fn build(definition: &str) -> Result<Bundle> {
    let d = parse(definition)?;
    let slug = d.id.replace('/', "-");
    let (pdf, truth) = draw(&d, &slug)?;
    ensure!(
        truth
            .iter()
            .all(|r| r["bbox"][3].as_f64().is_some_and(|bottom| bottom < PAGE_H - 60.0)),
        "the table runs off the page: list fewer analytes or lower row_height"
    );
    let template = template(&d)?;

    let printed: Vec<Value> = truth
        .iter()
        .map(|r| {
            json!({
                "page": r["page"], "name": r["name"], "value": r["value"], "unit": r["unit"],
                "ref_range": r["ref_range"], "flag": r["flag"],
            })
        })
        .collect();
    let read = read_back(&pdf, &template).context("the sample does not read back")?;
    if let Some(i) = (0..printed.len().max(read.len())).find(|&i| printed.get(i) != read.get(i)) {
        let show = |r: Option<&Value>| r.map_or("nothing".to_string(), Value::to_string);
        bail!(
            "the sample does not read back: row {} prints {} and reads as {}. Move the columns apart or check \
             the header words",
            i + 1,
            show(printed.get(i)),
            show(read.get(i))
        );
    }

    let mut on_page = 0;
    let mut page = 0;
    let rows: Vec<Value> = printed
        .iter()
        .map(|r| {
            let p = r["page"].as_u64().unwrap_or(0) as usize;
            on_page = if p == page { on_page + 1 } else { 1 };
            page = p;
            json!({
                "id": format!("{slug}-p{p}-r{on_page:02}"),
                "page": r["page"], "language": d.languages[p - 1].code(),
                "name": r["name"], "value": r["value"], "unit": r["unit"],
                "ref_range": r["ref_range"], "flag": r["flag"],
            })
        })
        .collect();
    let expected = pretty(&json!({"id": d.id, "synthetic": true, "rows": rows}))?;

    let mut files = vec![(TEMPLATE, template.into_bytes()), (SAMPLE, pdf), (EXPECTED, expected)];
    let listed: Vec<Value> = files
        .iter()
        .map(|(name, bytes)| json!({"name": name, "sha256": hex::encode(Sha256::digest(bytes))}))
        .collect();
    let manifest = json!({"id": d.id, "synthetic": true, "manifest": MANIFEST, "files": listed});
    files.push((MANIFEST, pretty(&manifest)?));
    Ok(Bundle { files })
}

/// Write the bundle to a new or empty folder, or over an earlier bundle. A folder that holds anything
/// else is left alone, so what is in it afterwards is generated content only.
pub fn write(bundle: &Bundle, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let mut present = BTreeSet::new();
    for entry in std::fs::read_dir(dir)? {
        present.insert(entry?.file_name().to_string_lossy().into_owned());
    }
    let ours = |name: &String| bundle.files.iter().any(|(n, _)| n == name);
    ensure!(
        present.is_empty() || (present.contains(MANIFEST) && present.iter().all(ours)),
        "{} is not empty and is not an earlier bundle: name a new folder",
        dir.display()
    );
    for (name, bytes) in &bundle.files {
        std::fs::write(dir.join(name), bytes).with_context(|| format!("cannot write {name}"))?;
    }
    Ok(())
}
