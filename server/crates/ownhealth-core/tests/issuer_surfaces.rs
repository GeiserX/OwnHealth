//! Every place that reads or emits an issuer goes through `ownhealth_core::issuer`.
//!
//! A source label (`"LabNorte · 2026-09-14 · p2"`, `"Hospital Norte · Observation · 2026-09-14"`), a
//! document's provider name and the lab part of an alias group (`name@labnorte`) name who issued a
//! document. A reader sees them only with the scope the document itself needs. This test scans the
//! server's source (test code left out) for every place that emits such a field or reads it from the
//! database, and compares the list with the one below. A new place fails the test until it is listed
//! here, with the reason it is safe; a listed place that answers a reader must go through the issuer
//! module.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regex::Regex;

/// (what is looked for, its pattern, every file that holds it and why that is safe). A file marked
/// `ISSUER` answers a reader, so it must also use the issuer module.
const ISSUER: &str = "goes through ownhealth_core::issuer";

/// (what is looked for, its pattern, the files that hold it with the reason each is safe).
type Surface = (&'static str, &'static str, Vec<(&'static str, &'static str)>);

fn surfaces() -> Vec<Surface> {
    vec![
        (
            "a src_label field",
            r#""src_label""#,
            vec![
                ("ownhealth-api/src/routes/observations.rs", ISSUER),
                ("ownhealth-api/src/routes/timeline.rs", ISSUER),
                ("ownhealth-rules/src/glance.rs", ISSUER),
            ],
        ),
        (
            "an alias_group field",
            r#""alias_group":"#,
            vec![
                ("ownhealth-api/src/routes/observations.rs", ISSUER),
                ("ownhealth-api/src/routes/records.rs", ISSUER),
                ("ownhealth-mcp/src/tools/source.rs", ISSUER),
                (
                    "ownhealth-api/src/routes/documents.rs",
                    "the expected tests of a document the reader may open, under its own scope",
                ),
                (
                    "ownhealth-rules/src/glance.rs",
                    "marker keys of the rule pack, never an unmapped name@lab group",
                ),
                (
                    "ownhealth-rules/src/drugs.rs",
                    "lab keys of the rule pack, never an unmapped name@lab group",
                ),
                ("ownhealth-ops/src/demo_base.rs", "writes the demo profile"),
            ],
        ),
        (
            "a read of a source label",
            r"\bs\.label\b|\blabel\b[^\x22]*\bfrom src\b|select \* from src\b",
            vec![
                ("ownhealth-core/src/issuer.rs", ISSUER),
                ("ownhealth-rules/src/summary.rs", ISSUER),
                (
                    "ownhealth-core/src/provenance.rs",
                    "resolve_src; its callers hide the issuer with ResolvedSrc::hide_issuer",
                ),
                (
                    "ownhealth-api/src/routes/inboxes.rs",
                    "the label of an inbox connection",
                ),
                ("ownhealth-api/src/routes/shl.rs", "the label of a SMART Health Link"),
                ("ownhealth-core/src/sources.rs", "the label of a connection"),
                ("ownhealth-devices/src/scores.rs", "the label of a wearable source"),
                ("ownhealth-inbox/src/email/mod.rs", "the label of a sender rule"),
                (
                    "ownhealth-mcp/src/tools/propose.rs",
                    "writes an agent proposal's own label",
                ),
            ],
        ),
        (
            "a read of a document's provider name",
            r"\bd\.provider_name\b|\bprovider_name\b[^\x22]*\bfrom document\b",
            vec![
                ("ownhealth-core/src/issuer.rs", ISSUER),
                ("ownhealth-rules/src/summary.rs", ISSUER),
                ("ownhealth-mcp/src/tools/pending.rs", ISSUER),
                (
                    "ownhealth-api/src/routes/documents.rs",
                    "the document routes, each under the document's own scope",
                ),
                (
                    "ownhealth-core/src/provenance.rs",
                    "writes a region label when a value is read",
                ),
                (
                    "ownhealth-core/src/dedup.rs",
                    "compares labs to find a duplicate; never shown",
                ),
                (
                    "ownhealth-normalize/src/store.rs",
                    "the lab slug of an unmapped group when a value is stored",
                ),
                (
                    "ownhealth-rules/src/engine.rs",
                    "marks a change of lab on a series; never shown",
                ),
                (
                    "ownhealth-rules/src/gaps.rs",
                    "matches a visit's provider to a report; only the visit's own provider is shown",
                ),
            ],
        ),
    ]
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "tests" && name != "target" {
                sources(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && name != "tests.rs" {
            out.push(path);
        }
    }
}

/// The file's code without its unit tests.
fn code(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    match text.find("#[cfg(test)]\nmod tests") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

#[test]
fn every_issuer_surface_is_listed_and_goes_through_the_issuer_module() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates directory");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).expect("the crates directory").flatten() {
        sources(&entry.path().join("src"), &mut files);
    }
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|p| {
            let rel = p.strip_prefix(crates).unwrap_or(p).to_string_lossy().replace('\\', "/");
            (rel, code(p))
        })
        .collect();
    assert!(
        files.contains_key("ownhealth-core/src/issuer.rs"),
        "the scan found no source: {crates:?}"
    );
    let mut problems = Vec::new();
    for (what, pattern, listed) in surfaces() {
        let re = Regex::new(pattern).expect("a valid pattern");
        let found: Vec<&str> = files
            .iter()
            .filter(|(_, text)| re.is_match(text))
            .map(|(f, _)| f.as_str())
            .collect();
        for f in &found {
            match listed.iter().find(|(l, _)| l == f) {
                None => problems.push(format!(
                    "{f} holds {what}: show it through ownhealth_core::issuer, then list it here"
                )),
                Some((_, why)) if *why == ISSUER && !files[*f].contains("issuer") => {
                    problems.push(format!("{f} holds {what} without ownhealth_core::issuer"));
                }
                Some(_) => {}
            }
        }
        for (l, _) in &listed {
            if !found.contains(l) {
                problems.push(format!(
                    "{l} is listed for {what} but holds none: remove it from the list"
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
