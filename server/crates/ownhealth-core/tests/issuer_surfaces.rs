//! Every line that reads or emits an issuer goes through `ownhealth_core::issuer`, or is reviewed.
//!
//! A source label (`"LabNorte · 2026-09-14 · p2"`, `"Hospital Norte · Observation · 2026-09-14"`), a
//! document's provider name, the lab part of an alias group (`name@labnorte`) and a vendor template's
//! id (`template:es/labnorte`) name who issued a document. A reader sees them only with the scope the
//! document itself needs. This test scans the server's source (test code left out) line by line for
//! every place that emits such a field or reads it, whatever the table alias or variable is called:
//! - an issuer-bearing output key (`"src_label"`, `"alias_group"`, `"alias_groups"`, `"lab"`,
//!   `"parser"`, `"provider_name"`, `"extractor"`), as a `json!` key, a map insert or a get;
//! - a generic key (`"group"`, `"label"`, `"provider"`) in a file that holds issuer data;
//! - a read of the columns themselves (`provider_name`, `extractor`), of `DocIssuer::raw`, of
//!   `resolve_src`, and any SQL that reads `label` or `*` from `src`, or `*` from `document` or
//!   `extraction_run`.
//!
//! A matching line passes when it calls an issuer helper ([`HELPERS`]). Every other matching line
//! must be listed, as written, in `issuer_surfaces.snap` under a `-- ` line that says why it is safe.
//! A new line, or a listed line that changed, fails until someone reviews it; a listed line that is
//! gone fails until it is removed. The module itself, `issuer.rs`, is not scanned.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regex::Regex;

/// The issuer module's functions that show an issuer only to a reader allowed to see it. A line that
/// calls one is guarded.
const HELPERS: &[&str] = &[
    "group_shown",
    "groups_shown",
    "groups_named",
    "src_label_shown",
    "src_labels",
    "parser_shown",
    "label_without_issuer",
    "fhir_label_without_issuer",
    "group_without_issuer",
];

/// An output key that only ever carries an issuer, or a value that holds one.
const ISSUER_KEYS: &str = r#""(src_label|alias_group|alias_groups|lab|parser|provider_name|extractor)""#;

/// An output key of a more general name, scanned in files that hold issuer data.
const GENERIC_KEYS: &str = r#""(group|label|provider)""#;

/// A read of an issuer: the columns, the raw issuer of a document, a resolved source.
const READS: &str = r"\bprovider_name\b|\bextractor\b|\bDocIssuer::raw\b|\.raw\(\)|\bresolve_src\b";

/// What makes a file hold issuer data: it names an issuer column or type, or reads a table that
/// holds one.
const HOLDS: &str = r"\balias_group\b|\bprovider_name\b|\bextractor\b|\bissuer\b|\bresolve_src\b|\bResolvedSrc\b|\bObservation\b|(?i:\b(from|join)\s+(src|document|observation|extraction_run)\b)";

const SNAPSHOT: &str = "tests/issuer_surfaces.snap";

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

/// The file's code without its unit tests, whatever attributes the test module carries.
fn code(text: &str) -> &str {
    #[allow(clippy::unwrap_used)]
    let tests = Regex::new(r"#\[cfg\(test\)\]\n(?:#\[[^\n]*\]\n)*mod tests").unwrap();
    match tests.find(text) {
        Some(m) => &text[..m.start()],
        None => text,
    }
}

/// The line text a surface is listed by: trimmed, as written.
fn line_key(line: &str) -> String {
    line.trim().to_string()
}

/// Every unguarded surface line of one file's code, in order, with repeats.
fn surfaces_of(code: &str) -> Vec<String> {
    let issuer_keys = Regex::new(ISSUER_KEYS).expect("a valid pattern");
    let generic_keys = Regex::new(GENERIC_KEYS).expect("a valid pattern");
    let reads = Regex::new(READS).expect("a valid pattern");
    let holds = Regex::new(HOLDS).expect("a valid pattern");
    let helpers = Regex::new(&format!(r"\b({})\b", HELPERS.join("|"))).expect("a valid pattern");
    // the code's tokens that hold quotes, left to right so none starts inside another: a raw string,
    // a string (over lines: an SQL statement is one), a char literal, a line comment
    let token = Regex::new(r##"(?s)r#"(.*?)"#|r"([^"]*)"|"((?:[^"\\]|\\.)*)"|'(?:[^'\\\n]|\\.)'|//[^\n]*"##)
        .expect("a valid pattern");
    let src_label_sql = Regex::new(r"(?is)\b(from|join)\s+src\b.*(\blabel\b|\*)|(\blabel\b|\*).*\b(from|join)\s+src\b")
        .expect("a valid pattern");
    let star_sql = Regex::new(r"(?is)select\s+(distinct\s+)?(\w+\.)?\*.*\b(from|join)\s+(document|extraction_run)\b")
        .expect("a valid pattern");
    let lines: Vec<&str> = code.lines().collect();
    let holds_issuer = holds.is_match(code);
    let mut hit = BTreeSet::new();
    for (n, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        if issuer_keys.is_match(line) || reads.is_match(line) || (holds_issuer && generic_keys.is_match(line)) {
            hit.insert(n);
        }
    }
    for caps in token.captures_iter(code) {
        let Some(sql) = caps.get(1).or_else(|| caps.get(2)).or_else(|| caps.get(3)) else {
            continue;
        };
        if src_label_sql.is_match(sql.as_str()) || star_sql.is_match(sql.as_str()) {
            hit.insert(code[..sql.start()].matches('\n').count());
        }
    }
    hit.into_iter()
        .filter(|&n| !helpers.is_match(lines[n]))
        .map(|n| line_key(lines[n]))
        .collect()
}

/// The reviewed lines of `issuer_surfaces.snap`: by file, every line with the reason above it.
/// `== <file>` opens a file, `-- <why>` a reason, `##` a comment, and every other non-empty line is
/// a surface.
fn reviewed(text: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut file: Option<String> = None;
    let mut why = false;
    for (n, line) in text.lines().enumerate() {
        if line.starts_with("##") {
            continue;
        }
        if let Some(f) = line.strip_prefix("== ") {
            file = Some(f.trim().to_string());
            why = false;
            if out.insert(f.trim().to_string(), Vec::new()).is_some() {
                return Err(format!("line {}: {f} is listed twice", n + 1));
            }
        } else if let Some(reason) = line.strip_prefix("-- ") {
            if reason.trim().is_empty() {
                return Err(format!("line {}: a reason says nothing", n + 1));
            }
            why = true;
        } else if !line.trim().is_empty() {
            let Some(f) = &file else {
                return Err(format!("line {}: a surface before any file", n + 1));
            };
            if !why {
                return Err(format!("line {}: a surface with no reason above it", n + 1));
            }
            out.entry(f.clone()).or_default().push(line_key(line));
        }
    }
    Ok(out)
}

/// The multiset difference `a - b`.
fn minus(a: &[String], b: &[String]) -> Vec<String> {
    let mut left = b.to_vec();
    a.iter()
        .filter(|x| match left.iter().position(|y| y == *x) {
            Some(i) => {
                left.swap_remove(i);
                false
            }
            None => true,
        })
        .cloned()
        .collect()
}

/// Every problem of the scanned files `files` (path -> code) against the reviewed snapshot `snap`.
fn problems(files: &BTreeMap<String, String>, snap: &str) -> Vec<String> {
    let listed = match reviewed(snap) {
        Ok(l) => l,
        Err(e) => return vec![format!("{SNAPSHOT}: {e}")],
    };
    let mut problems = Vec::new();
    let found: BTreeMap<&str, Vec<String>> = files
        .iter()
        .map(|(f, text)| (f.as_str(), surfaces_of(code(text))))
        .filter(|(_, s)| !s.is_empty())
        .collect();
    for (f, lines) in &found {
        let known = listed.get(*f).cloned().unwrap_or_default();
        for line in minus(lines, &known) {
            problems.push(format!(
                "{f}: {line}\n    show it through ownhealth_core::issuer, or list it in {SNAPSHOT} under a reason"
            ));
        }
    }
    for (f, known) in &listed {
        let lines = found.get(f.as_str()).cloned().unwrap_or_default();
        for line in minus(known, &lines) {
            problems.push(format!(
                "{f}: {line}\n    is listed in {SNAPSHOT} but no longer in the code: remove it"
            ));
        }
    }
    problems
}

/// The server's source files, by path from the crates directory.
fn server_sources() -> BTreeMap<String, String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates directory");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).expect("the crates directory").flatten() {
        sources(&entry.path().join("src"), &mut files);
    }
    files
        .iter()
        .map(|p| {
            let rel = p.strip_prefix(crates).unwrap_or(p).to_string_lossy().replace('\\', "/");
            (rel, std::fs::read_to_string(p).unwrap_or_default())
        })
        .filter(|(rel, _)| rel != "ownhealth-core/src/issuer.rs")
        .collect()
}

fn snapshot() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(SNAPSHOT)).expect("the reviewed snapshot")
}

#[test]
fn every_issuer_surface_goes_through_the_issuer_module_or_is_reviewed() {
    let files = server_sources();
    assert!(
        files.contains_key("ownhealth-core/src/lib.rs"),
        "the scan found no source"
    );
    let problems = problems(&files, &snapshot());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_helper_the_scan_trusts_is_in_the_issuer_module() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/issuer.rs");
    let module = std::fs::read_to_string(path).expect("the issuer module");
    for helper in HELPERS {
        let defined = Regex::new(&format!(r"pub\s+(async\s+)?fn\s+{helper}\s*[<(]")).expect("a valid pattern");
        assert!(
            defined.is_match(code(&module)),
            "{helper} is not a function of ownhealth_core::issuer"
        );
    }
}

/// The scan itself: each kind of surface is found whatever its alias, in a file already listed, and
/// a line that calls an issuer helper passes.
#[test]
fn the_scan_finds_every_kind_of_surface() {
    let found = |code: &str| surfaces_of(code);
    // an issuer key, as a json key and as a map insert
    assert_eq!(found(r#"let v = json!({"lab": doc.name});"#).len(), 1);
    assert_eq!(found(r#"m.insert("alias_group".into(), json!(g));"#).len(), 1);
    assert_eq!(found(r#"m.insert("alias_groups".into(), json!(gs));"#).len(), 1);
    assert_eq!(found(r#"x.insert("parser".into(), json!(p));"#).len(), 1);
    // a generic key only where the file holds issuer data
    assert_eq!(found(r#"json!({"provider": oauth.name})"#).len(), 0);
    assert_eq!(
        found("let r: Observation = o;\njson!({\"group\": r.alias_group})").len(),
        1
    );
    // the columns, under any alias, and the vendor template
    assert_eq!(found(r#"query("select doc.provider_name from document doc")"#).len(), 1);
    assert_eq!(
        found(r#"query("select x.extractor, x.extractor_version from extraction_run x")"#).len(),
        1
    );
    // a source label or a whole row read from src, under any alias and over lines
    assert_eq!(
        found("query(\"select z.kind, z.label \\\n from src z where z.id = $1\")").len(),
        1
    );
    assert_eq!(found(r#"query("select * from src where id = $1")"#).len(), 1);
    assert_eq!(found(r#"query("select q.* from document q where q.id = $1")"#).len(), 1);
    assert_eq!(found(r#"query("select kind from src where id = $1")"#).len(), 0);
    // a quote in a char literal or a raw string does not hide the SQL after it
    assert_eq!(
        found("let q = '\"';\nlet r = r#\"a \"quoted\" word\"#;\nquery(\"select label from src\")").len(),
        1
    );
    // the raw issuer and a resolved source
    assert_eq!(found("let lab = labs.get(&d).and_then(DocIssuer::raw);").len(), 1);
    assert_eq!(found("let s = resolve_src(conn, id).await?;").len(), 1);
    // a line that calls an issuer helper is guarded
    assert_eq!(
        found(r#"json!({"alias_group": issuer::group_shown(doc, &perm, &g)})"#).len(),
        0
    );
    // test code and comments are left out
    assert_eq!(found(r#"// json!({"lab": x})"#).len(), 0);
    assert_eq!(
        code("fn a() {}\n#[cfg(test)]\nmod tests {\n json!({\"lab\": x});\n}"),
        "fn a() {}\n"
    );
    assert_eq!(
        code("fn a() {}\n#[cfg(test)]\n#[allow(clippy::unwrap_used)]\nmod tests {\n json!({\"lab\": x});\n}"),
        "fn a() {}\n"
    );
}

/// The guard goes red on a new emitter in a file it already lists, on a listed line that changed, and
/// on a listed line that is gone; a snapshot line with no reason is refused.
#[test]
fn the_guard_fails_on_a_new_or_changed_line_in_a_listed_file() {
    let file = "ownhealth-api/src/routes/x.rs".to_string();
    let reviewed_code = "fn f(r: &Observation) -> Value {\n    json!({\"group\": shown})\n}\n";
    let snap = format!("== {file}\n-- shown comes from issuer::group_shown above\njson!({{\"group\": shown}})\n");
    let files = |code: &str| BTreeMap::from([(file.clone(), code.to_string())]);
    assert_eq!(problems(&files(reviewed_code), &snap), Vec::<String>::new());
    // a new emitter in the same, already listed file
    let added = reviewed_code.replace("    json!", "    json!({\"lab\": doc.provider});\n    json!");
    let got = problems(&files(&added), &snap);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert!(got[0].contains(r#"json!({"lab": doc.provider});"#), "{got:#?}");
    // a listed line that changed: the new text is unreviewed and the old one is stale
    let changed = reviewed_code.replace("shown", "r.alias_group");
    assert_eq!(problems(&files(&changed), &snap).len(), 2);
    // a listed line that is gone
    assert_eq!(problems(&files("fn f() {}\n"), &snap).len(), 1);
    // a surface with no reason above it
    let bare = format!("== {file}\njson!({{\"group\": shown}})\n");
    assert_eq!(problems(&files(reviewed_code), &bare).len(), 1);
}
