//! Every reader of relatives outside the family module goes through `family::gate` (#305 review,
//! findings 1, 3, 4, 10, 17). A shared relative's sensitivity comes from its resolved inputs, so a
//! read that fills a relative itself, or checks its labels alone, can show what a sensitive file
//! said. This test reads the source of every crate and fails on such a read outside
//! `ownhealth-core/src/family.rs` and `ownhealth-core/src/family/`. Test code is exempt.

use std::path::{Path, PathBuf};

/// Calls that read a relative or shared facts without the caller's grant.
const UNGATED: &[&str] = &[
    "family::get(",
    "family::get_at(",
    "family::list(",
    "hydrate_with_current_sensitivity(",
    "shared::current(",
    "shared::resolved_at(",
    "shared::load(",
    "shared::hydrate(",
    "relative_visible(",
];

/// A label check that stands in for an access check. In a family file it must be
/// `Member::is_sensitive`; a line that only shows or validates labels says so with a
/// `gate: labels` comment on the line before.
const LABELS: &str = "sensitivity.is_empty()";
const LABELS_OK: &str = "gate: labels";

fn crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The non-test source of one file: everything before its first `#[cfg(test)]`.
fn non_test(text: &str) -> &str {
    text.find("#[cfg(test)]").map_or(text, |i| &text[..i])
}

/// The ungated reads in `files`, as `path:line: text`.
fn violations(files: &[PathBuf]) -> Vec<String> {
    let root = crates();
    let mut found = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "ownhealth-core/src/family.rs" || rel.starts_with("ownhealth-core/src/family/") {
            continue;
        }
        let text = std::fs::read_to_string(path).expect("read source");
        let family_file = rel.contains("family");
        let lines: Vec<&str> = non_test(&text).lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            let ungated = UNGATED.iter().any(|call| code.contains(call));
            let labels = family_file && code.contains(LABELS) && !(i > 0 && lines[i - 1].contains(LABELS_OK));
            if ungated || labels {
                found.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    found
}

#[test]
fn every_family_reader_goes_through_the_gate() {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates()).expect("crates").flatten() {
        rust_files(&entry.path().join("src"), &mut files);
    }
    assert!(files.len() > 50, "the scan found only {} files", files.len());
    let found = violations(&files);
    assert!(
        found.is_empty(),
        "read relatives through family::gate, or mark a label-only line:\n{}",
        found.join("\n")
    );
}

/// The scan itself catches an ungated read and a bare label check: a check that cannot fail is
/// not a check.
#[test]
fn the_scan_catches_an_ungated_read() {
    let dir = std::env::temp_dir().join(format!("family-gate-scan-{}", std::process::id()));
    let src = dir.join("ownhealth-family-probe").join("src");
    std::fs::create_dir_all(&src).expect("probe dir");
    let probe = src.join("family_probe.rs");
    std::fs::write(
        &probe,
        "fn a() { family::get(&mut c, id); }\nfn b(m: &Member) -> bool { m.sensitivity.is_empty() }\n\
         // gate: labels\nfn c(m: &MemberIn) -> bool { m.sensitivity.is_empty() }\n\
         #[cfg(test)]\nfn d() { family::get(&mut c, id); }\n",
    )
    .expect("probe file");
    let found = violations(std::slice::from_ref(&probe));
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found[0].ends_with(":1: fn a() { family::get(&mut c, id); }"),
        "{found:?}"
    );
    assert!(found[1].contains(":2: "), "{found:?}");
}
