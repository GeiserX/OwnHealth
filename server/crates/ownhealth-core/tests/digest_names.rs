//! An import whose file has no id of its own is named by a digest, and `documents::names_file_digest` keeps such a name
//! from who may not open the file (#599). `documents::DigestKey` makes every such name, so the rule knows its form. This
//! test finds a name that is made of a digest anywhere else.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

/// Names that end in the start of a digest and name no file, by source file and text.
const REVIEWED: [(&str, &str); 4] = [
    // free text in the arguments of a logged call
    ("ownhealth-core/src/audit.rs", "h:{}"),
    // one record of a wearable vendor
    ("ownhealth-devices/src/openwearables.rs", "ow{kind}:{}"),
    // one entry of a file that gave it no id
    ("ownhealth-ingest-structured/src/ccda/convert.rs", "ccda-{}"),
    ("ownhealth-ingest-structured/src/fhir/mod.rs", "sha-{}"),
];

/// A word, a separator and a value, in a statement that takes the first digits of a digest.
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"format!\(\s*"([^"]*\w[^"]*[-:]\{\w*\})"([^;]{0,160}?)(?:\[\.\.=?\d+\]|\.get\(\.\.=?\d+\)|\.take\(\d+\))"#,
    )
    .expect("a valid pattern")
});
static DIGEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)sha|digest|hash|hex::encode").expect("a valid pattern"));
static TESTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"#\[cfg\(test\)\]\n(?:#\[[^\n]*\]\n)*mod tests").expect("a valid pattern"));

fn names(code: &str) -> Vec<String> {
    let of_a_digest = NAME.captures_iter(code).filter(|found| DIGEST.is_match(&found[2]));
    of_a_digest.map(|found| found[1].to_string()).collect()
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source folder").flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") && path.file_name().is_some_and(|n| n != "tests.rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_the_shared_rule_names_an_import_by_a_digest() {
    // the pattern sees the ways to write such a name
    for made in [
        r#"let key = format!("new-{}", &sha[..12]);"#,
        r#"format!("new-{}", card.digest.get(..16).unwrap_or(&card.digest))"#,
        "format!(\n    \"new:{}\",\n    &hex::encode(Sha256::digest(bytes))[..16]\n)",
    ] {
        assert_eq!(names(made).len(), 1, "{made}");
    }
    assert!(names(r#"format!("day-{}", &date[..10])"#).is_empty());

    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    for krate in std::fs::read_dir(&crates).expect("the crates").flatten() {
        let src = krate.path().join("src");
        let mut files = Vec::new();
        if src.is_dir() {
            sources(&src, &mut files);
        }
        for file in files {
            let text = std::fs::read_to_string(&file).expect("a source file");
            let code = TESTS.split(&text).next().unwrap_or_default();
            let place = file
                .strip_prefix(&crates)
                .expect("a path in the crates")
                .display()
                .to_string();
            found.extend(names(code).into_iter().map(|name| (place.clone(), name)));
        }
    }
    found.sort();
    let reviewed = REVIEWED.map(|(place, name)| (place.to_string(), name.to_string()));
    assert_eq!(
        found, reviewed,
        "name an import with `documents::DigestKey`, or list the name here with its reason"
    );
}
