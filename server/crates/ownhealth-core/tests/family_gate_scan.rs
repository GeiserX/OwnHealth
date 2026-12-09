//! Every reader of relatives outside the family module goes through `family::gate` (#305 review,
//! findings 1, 3, 4, 10, 17). A shared relative's sensitivity comes from its resolved inputs, and a
//! local relative's from its labels and its generic restriction, so a read that fills a relative
//! itself, or checks its labels alone, can show what it must not. This test reads the source of every
//! crate (test code exempt) and fails on:
//!
//! - an ungated read of relatives outside `ownhealth-core/src/family.rs` and `ownhealth-core/src/family/`;
//! - a label check that stands in for the sensitivity of a relative: `sensitivity.is_empty()` in any
//!   family file, the family module included, or on a `member` anywhere. The rule is
//!   `Member::is_sensitive` (`MemberIn::is_sensitive` for a version not stored yet);
//! - SQL that reads `family_member` and filters on a `sensitivity` column (`= '{}'`, `<> '{}'`,
//!   `cardinality(...)`): the rule in SQL is `family_member_access.sensitive`, which joins the labels,
//!   the restriction and a shared relative's inputs (#305 review round 6: a hint query that checked
//!   the labels alone let a restricted relative feed hints).

use std::path::{Path, PathBuf};

use regex::Regex;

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

/// A label check that stands in for an access check. In a family file, or on a `member`, it must be
/// `Member::is_sensitive`; a line that only shows or validates labels says so with a
/// `gate: labels` comment on the line before.
const LABELS: &str = "sensitivity.is_empty()";
const MEMBER_LABELS: &str = "member.sensitivity.is_empty()";
const LABELS_OK: &str = "gate: labels";

/// The string literals of Rust source (comments and character literals skipped), as written.
fn literals() -> Regex {
    Regex::new(
        r#####"(?s)//[^\n]*|/\*.*?\*/|b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|(?P<sql>r###".*?"###|r##".*?"##|r#".*?"#|r".*?"|"(?:\\.|[^"\\])*")"#####,
    )
    .expect("literal pattern")
}

/// SQL that reads the relative table (not one of its `family_member_*` relations).
fn names_family_member() -> Regex {
    Regex::new(r"(?i)\bfamily_member\b(?:[^_]|$)").expect("table pattern")
}

/// A filter on a `sensitivity` column: compared with the empty array (`'{}'`, or `'{{}}'` in a
/// `format!` string), or counted with `cardinality`.
fn sensitivity_filter() -> Regex {
    Regex::new(r"(?i)\bsensitivity\s*(?:=|<>|!=)\s*'\{\{?\}\}?'|\bcardinality\s*\(\s*(?:\w+\s*\.\s*)?sensitivity\s*\)")
        .expect("filter pattern")
}

/// The literals of `text` that read `family_member` and filter on a sensitivity column, by line.
fn sql_label_filters(text: &str) -> Vec<(usize, String)> {
    let (table, filter) = (names_family_member(), sensitivity_filter());
    literals()
        .captures_iter(text)
        .filter_map(|c| c.name("sql"))
        .filter(|sql| table.is_match(sql.as_str()) && filter.is_match(sql.as_str()))
        .map(|sql| {
            let line = text[..sql.start()].bytes().filter(|&b| b == b'\n').count() + 1;
            (line, sql.as_str().split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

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
        let family_module = rel == "ownhealth-core/src/family.rs" || rel.starts_with("ownhealth-core/src/family/");
        let text = std::fs::read_to_string(path).expect("read source");
        let family_file = rel.contains("family");
        let source = non_test(&text);
        let lines: Vec<&str> = source.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            let ungated = !family_module && UNGATED.iter().any(|call| code.contains(call));
            let label_check = (family_file && code.contains(LABELS)) || code.contains(MEMBER_LABELS);
            let labels = label_check && !(i > 0 && lines[i - 1].contains(LABELS_OK));
            if ungated || labels {
                found.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
        for (line, sql) in sql_label_filters(source) {
            found.push(format!("{rel}:{line}: filters relatives on their labels: {sql}"));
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
        "read relatives through family::gate, check Member::is_sensitive (family_member_access.sensitive in SQL), \
         or mark a label-only line:\n{}",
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

/// Positive control of the SQL rule: every shape of a label filter on the relative table fails, a
/// filter through `family_member_access` and a filter on another table pass.
#[test]
fn the_scan_catches_a_relative_query_that_filters_on_labels() {
    let fails = [
        // the hint query of #305 review round 6
        r#""select m.id from family_share s join family_member m on m.id = s.member_id \
           where m.profile_id = $1 and ($3 or m.sensitivity = '{{}}')""#,
        r#""select id from family_member where profile_id = $1 and ($2 or sensitivity = '{}')""#,
        r#""select id from family_member m where cardinality(m.sensitivity) = 0""#,
        r#""select id from FAMILY_MEMBER m where m.sensitivity <> '{}'""#,
        r##"r#"select id from family_member m
              where ($2 or (m.sensitivity = '{}' and not m.restricted))"#"##,
    ];
    let source: String = fails.iter().map(|l| format!("let _ = {l};\n")).collect();
    let found = sql_label_filters(&source);
    assert_eq!(found.len(), fails.len(), "missed: {found:#?}");
    let passes = r#"
        let _ = "select id from family_member m join family_member_access access on access.id = m.id \
                 where ($2 or not access.sensitive)";
        let _ = "select id from observation o where o.sensitivity = '{{}}'";
        let _ = "select m.sensitivity from family_member m where m.id = $1";
        let _ = "select 1 from family_member_link l where cardinality(l.sensitivity) = 0";
        // "select id from family_member where sensitivity = '{}'" in a comment is not SQL
    "#;
    assert!(sql_label_filters(passes).is_empty(), "{:#?}", sql_label_filters(passes));
}
