//! Every reader of relatives outside the family module goes through `family::gate` (#305 review,
//! findings 1, 3, 4, 10, 17). A shared relative's sensitivity comes from its resolved inputs, and a
//! local relative's from its labels and its generic restriction, so a read that fills a relative
//! itself, or checks its labels alone, can show what it must not. This test reads the source of every
//! crate (test code exempt) and every live view and function of `migrations/*.sql`, and fails on:
//!
//! - an ungated read of relatives outside `ownhealth-core/src/family.rs` and `ownhealth-core/src/family/`;
//! - a label check without the restriction, in any file that deals with relatives (the family module,
//!   or any file that names `family`, a `Member`, a `FamilyMemberHistory` or a held `"member"`):
//!   `sensitivity.is_empty()`, a raw resource's `sensitivity(r).is_empty()`, or a held payload's
//!   `get("sensitivity")`. The rules are `Member::is_sensitive` (`MemberIn::is_sensitive` for a version
//!   not stored yet), `mapping::is_sensitive` for a FHIR resource as received, and the review list's
//!   `held_sensitive` for a held payload. A line that names the restriction passes; a line that only
//!   shows or validates labels says so with a `gate: labels` comment on the line before (#328 review
//!   round 4: the review list checked a held relative's labels alone);
//! - SQL that reads `family_member` and filters on a `sensitivity` column (`= '{}'`, `<> '{}'`,
//!   `cardinality(...)`, `array_length(...)`): the rule in SQL is `family_member_access.sensitive`,
//!   which joins the labels, the restriction and a shared relative's inputs (#305 review round 6);
//! - SQL that filters a held relative on its labels (`'member'->'sensitivity'`) without its
//!   restriction: the rule is `oh_held_is_sensitive`.
//!
//! Rust literals are read as the program sees them, escapes and line continuations decoded, and a
//! filter kept apart from its query (a `format!` fragment, a `const`, a helper's literal) counts with
//! the queries of its function and of the file's top level.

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

/// A label check on a `member`, in any file.
const MEMBER_LABELS: &str = "member.sensitivity.is_empty()";
const LABELS_OK: &str = "gate: labels";

/// A label check in Rust: a struct's labels (`sensitivity.is_empty()`), a raw resource's
/// (`sensitivity(r).is_empty()`) or a held payload's (`get("sensitivity")`).
fn rust_label_check() -> Regex {
    Regex::new(r#"\bsensitivity\b(?:\s*\([^)]*\))?\s*\.\s*is_empty\s*\(\s*\)|\bget\s*\(\s*"sensitivity"\s*\)"#)
        .expect("label check pattern")
}

/// A line that checks the restriction, or the whole predicate.
fn rust_restriction() -> Regex {
    Regex::new(r"\brestricted\b|\bis_sensitive\b|\bheld_sensitive\b").expect("restriction pattern")
}

/// A file that deals with relatives.
fn names_relatives() -> Regex {
    Regex::new(r#"FamilyMemberHistory|\bfamily\b|\bMember(?:In)?\b|"member""#).expect("relatives pattern")
}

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

/// SQL that reads a held relative's labels: `'member'->'sensitivity'` in a review item's payload.
fn reads_held_member_labels() -> Regex {
    Regex::new(r"'member'\s*->>?\s*'sensitivity'").expect("payload pattern")
}

/// SQL that checks a relative's restriction, or calls the predicate that does.
fn sql_restriction() -> Regex {
    Regex::new(r"(?i)\brestricted\b|\boh_held_is_sensitive\b").expect("restriction pattern")
}

/// SQL that names the relation it reads: a whole query, not a fragment of one.
fn names_relation() -> Regex {
    Regex::new(r"(?i)\b(?:from|join|update|into)\b").expect("relation pattern")
}

/// A filter on a `sensitivity` column or key: compared with the empty array (`'{}'`, or `'{{}}'` in
/// a `format!` string), or counted with `cardinality`, `array_length` or `jsonb_array_length`.
fn sensitivity_filter() -> Regex {
    Regex::new(
        r"(?i)\bsensitivity'?\s*(?:=|<>|!=)\s*'\{\{?\}\}?'|\b(?:cardinality|array_length|jsonb_array_length)\s*\(\s*[^()]*\bsensitivity\b[^()]*\)",
    )
    .expect("filter pattern")
}

/// A Rust string literal as the program sees it: a raw literal as written, an ordinary one with its
/// escapes decoded. A `\` at the end of a line drops the line break and the next line's indent, so
/// `"sensitivity \` + newline + `= '{}'"` reads `sensitivity = '{}'`.
fn decode(literal: &str) -> String {
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        return raw
            .get(hashes + 1..raw.len().saturating_sub(hashes + 1))
            .unwrap_or_default()
            .to_string();
    }
    let body = literal.get(1..literal.len().saturating_sub(1)).unwrap_or_default();
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\n' | '\r') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some('u') => {
                let hex: String = chars
                    .by_ref()
                    .skip_while(|&c| c == '{')
                    .take_while(|&c| c != '}')
                    .collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// `text` with every comment and literal blanked (line breaks kept), so its braces are code.
fn code_only(text: &str) -> String {
    let mut out = text.as_bytes().to_vec();
    for m in literals().find_iter(text) {
        for b in out.get_mut(m.range()).into_iter().flatten() {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }
    String::from_utf8(out).expect("blanking whole literals keeps UTF-8")
}

/// A function body, as the byte offsets of its `{` and its `}`.
type Span = (usize, usize);

/// The body of every `fn` in `code`.
fn fn_bodies(code: &str) -> Vec<Span> {
    let bytes = code.as_bytes();
    let mut bodies = Vec::new();
    for m in Regex::new(r"\bfn\s+\w+").expect("fn pattern").find_iter(code) {
        let Some(open) = bytes
            .get(m.end()..)
            .and_then(|rest| rest.iter().position(|&b| b == b'{' || b == b';'))
            .map(|i| m.end() + i)
            .filter(|&i| bytes.get(i) == Some(&b'{'))
        else {
            continue;
        };
        let mut depth = 0usize;
        let mut close = bytes.len();
        for (i, &b) in bytes.iter().enumerate().skip(open) {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        bodies.push((open, close));
    }
    bodies
}

/// The innermost function body that holds byte `at`, or None at the top level.
fn function_of(bodies: &[Span], at: usize) -> Option<Span> {
    bodies
        .iter()
        .copied()
        .filter(|&(open, close)| open < at && at < close)
        .min_by_key(|&(open, close)| close - open)
}

/// The literals of `text` that filter a relative on its labels, by line: a query on `family_member`
/// with a label filter; a filter on a held relative's labels (`'member'->'sensitivity'`) without its
/// restriction; or a filter fragment (a literal that names no relation) whose function, or the file's
/// top level, reads relatives.
fn sql_label_filters(text: &str) -> Vec<(usize, String)> {
    let (table, held, restriction, relation, filter) = (
        names_family_member(),
        reads_held_member_labels(),
        sql_restriction(),
        names_relation(),
        sensitivity_filter(),
    );
    let bodies = fn_bodies(&code_only(text));
    let sql: Vec<(usize, Option<Span>, String)> = literals()
        .captures_iter(text)
        .filter_map(|c| c.name("sql"))
        .map(|m| (m.start(), function_of(&bodies, m.start()), decode(m.as_str())))
        .collect();
    // what a function reads: its own literals and the top level's (a fragment kept in a `const`); a
    // top-level fragment counts with every query of the file
    let reads_relatives = |function: Option<Span>| {
        sql.iter()
            .filter(|(_, f, _)| function.is_none() || f.is_none() || *f == function)
            .any(|(_, _, s)| table.is_match(s) || held.is_match(s))
    };
    sql.iter()
        .filter(|(_, function, s)| {
            filter.is_match(s)
                && (table.is_match(s)
                    || (held.is_match(s) && !restriction.is_match(s))
                    || (!relation.is_match(s) && reads_relatives(*function)))
        })
        .map(|(start, _, s)| {
            let line = text[..*start].bytes().filter(|&b| b == b'\n').count() + 1;
            (line, s.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

/// The statements of a migration, its `--` comments dropped, split on `;` outside `$$` bodies.
fn statements(sql: &str) -> Vec<String> {
    let code: String = sql
        .lines()
        .map(|l| l.split("--").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = Vec::new();
    let mut current = String::new();
    for (i, part) in code.split("$$").enumerate() {
        if i > 0 {
            current.push_str("$$");
        }
        if i % 2 == 1 {
            current.push_str(part);
            continue;
        }
        let mut pieces = part.split(';').peekable();
        while let Some(piece) = pieces.next() {
            current.push_str(piece);
            if pieces.peek().is_some() {
                out.push(std::mem::take(&mut current));
            }
        }
    }
    out.push(current);
    out.retain(|s| !s.trim().is_empty());
    out
}

/// The views and functions the database holds after `migrations` (file name, SQL) run in order: each
/// one's last `create`, unless a later `drop` removed it, as (file, name, definition).
fn live_definitions(migrations: &[(String, String)]) -> Vec<(String, String, String)> {
    let create = Regex::new(r"(?is)^\s*create\s+(?:or\s+replace\s+)?(?:materialized\s+)?(view|function)\s+([\w.]+)")
        .expect("create pattern");
    let drop = Regex::new(r"(?is)^\s*drop\s+(?:materialized\s+)?(view|function)\s+(?:if\s+exists\s+)?([\w.]+)")
        .expect("drop pattern");
    let mut live: Vec<(String, String, String)> = Vec::new();
    for (file, sql) in migrations {
        for statement in statements(sql) {
            if let Some(c) = create.captures(&statement) {
                let key = format!("{} {}", c[1].to_lowercase(), c[2].to_lowercase());
                live.retain(|(_, k, _)| *k != key);
                live.push((file.clone(), key, statement.clone()));
            } else if let Some(d) = drop.captures(&statement) {
                let key = format!("{} {}", d[1].to_lowercase(), d[2].to_lowercase());
                live.retain(|(_, k, _)| *k != key);
            }
        }
    }
    live
}

/// The live definitions that read relatives (`family_member`, or a held relative's labels) and filter
/// on labels without the restriction, as `file: view|function name`.
fn migration_label_filters(migrations: &[(String, String)]) -> Vec<String> {
    let (table, held, restriction, filter) = (
        names_family_member(),
        reads_held_member_labels(),
        sql_restriction(),
        sensitivity_filter(),
    );
    live_definitions(migrations)
        .into_iter()
        .filter(|(_, _, def)| {
            filter.is_match(def) && (table.is_match(def) || held.is_match(def)) && !restriction.is_match(def)
        })
        .map(|(file, key, _)| format!("{file}: {key} filters relatives on their labels without the restriction"))
        .collect()
}

fn crates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn migrations() -> Vec<(String, String)> {
    let dir = crates().join("../../migrations");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("migrations")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(&p).expect("read migration"))
        })
        .collect()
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
    let (label_check, restriction, relatives) = (rust_label_check(), rust_restriction(), names_relatives());
    let mut found = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let family_module = rel == "ownhealth-core/src/family.rs" || rel.starts_with("ownhealth-core/src/family/");
        let text = std::fs::read_to_string(path).expect("read source");
        let source = non_test(&text);
        let about_relatives = family_module || relatives.is_match(source);
        let lines: Vec<&str> = source.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            let ungated = !family_module && UNGATED.iter().any(|call| code.contains(call));
            let label = (about_relatives && label_check.is_match(code)) || code.contains(MEMBER_LABELS);
            let labels = label && !restriction.is_match(code) && !(i > 0 && lines[i - 1].contains(LABELS_OK));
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
    let migrations = migrations();
    assert!(
        migrations.len() > 50,
        "the scan found only {} migrations",
        migrations.len()
    );
    let mut found = violations(&files);
    found.extend(migration_label_filters(&migrations));
    assert!(
        found.is_empty(),
        "read relatives through family::gate, check Member::is_sensitive (mapping::is_sensitive for a \
         FHIR resource, held_sensitive for a held payload; family_member_access.sensitive or \
         oh_held_is_sensitive in SQL), or mark a label-only line:\n{}",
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

/// The label rule covers every file that deals with relatives, whatever its name, and every shape of
/// a label check: a raw resource's labels and a held payload's (#328 review round 4: the review list,
/// in `review_shown.rs`, checked a held relative's labels alone). A line that names the restriction,
/// or is marked, passes; a file about something else is not read.
#[test]
fn the_scan_catches_a_label_check_in_any_file_about_relatives() {
    let dir = std::env::temp_dir().join(format!("family-gate-labels-{}", std::process::id()));
    let src = dir.join("ownhealth-probe").join("src");
    std::fs::create_dir_all(&src).expect("probe dir");
    let shown = src.join("review_shown.rs");
    std::fs::write(
        &shown,
        "// a held \"member\" payload\n\
         fn a(r: &Value) -> bool { !mapping::sensitivity(r).is_empty() }\n\
         fn b(held: &Map) -> bool { truthy(held.get(\"sensitivity\")) }\n\
         fn c(m: &Value) -> bool { m.sensitivity.is_empty() }\n\
         fn d(r: &Value) -> bool { mapping::is_sensitive(r) }\n\
         fn e(held: &Map) -> bool { truthy(held.get(\"sensitivity\")) || truthy(held.get(\"restricted\")) }\n\
         // gate: labels\nfn f(o: &Map) -> bool { truthy(o.get(\"sensitivity\")) }\n",
    )
    .expect("probe file");
    let other = src.join("observations.rs");
    std::fs::write(&other, "fn g(o: &Obs) -> bool { o.sensitivity.is_empty() }\n").expect("probe file");
    let found = violations(&[shown, other]);
    std::fs::remove_dir_all(&dir).ok();
    let lines: Vec<&str> = found.iter().filter_map(|f| f.split(':').nth(1)).collect();
    assert_eq!(lines, ["2", "3", "4"], "{found:#?}");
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
        // #328 review round 4: a line continuation, an escape and `array_length` hid the filter
        "\"select id from family_member where sensitivity \\\n         = '{}'\"",
        r#""select id from family_member m where m.sensitivity\x20= '{}'""#,
        r#""select id from family_member m where array_length(m.sensitivity, 1) is null""#,
        // a held relative's labels without its restriction
        r#""select 1 from review_item r where jsonb_array_length(r.payload->'member'->'sensitivity') > 0""#,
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
        let _ = "select 1 from review_item r where oh_held_is_sensitive(r.payload->'member')";
        let _ = "select coalesce(r.payload->'record', r.payload->'member') from condition f \
                 join review_item r on true where cardinality(f.sensitivity) > 0";
        // "select id from family_member where sensitivity = '{}'" in a comment is not SQL
    "#;
    assert!(sql_label_filters(passes).is_empty(), "{:#?}", sql_label_filters(passes));
}

/// A filter kept apart from its query counts with it (#328 review round 4): a `format!` fragment
/// in the same function, a `const` at the top level, or a helper's literal in a file whose queries
/// read relatives. The same fragment beside a query on another table passes.
#[test]
fn the_scan_catches_a_filter_fragment_of_a_relative_query() {
    let fragment = r#"
        fn list(open: bool) -> String {
            let filter = "m.sensitivity = '{}'";
            format!("select m.id from family_member m where {filter}")
        }
    "#;
    assert_eq!(sql_label_filters(fragment).len(), 1, "a format! fragment");
    let constant = r#"
        const HIDE: &str = " and cardinality(m.sensitivity) = 0";
        fn list() -> String {
            format!("select m.id from family_member m where m.profile_id = $1{HIDE}")
        }
    "#;
    assert_eq!(sql_label_filters(constant).len(), 1, "a const fragment");
    let other = r#"
        fn list() -> String {
            let filter = "o.sensitivity = '{}'";
            format!("select o.id from observation o where {filter}")
        }
        fn relatives() -> &'static str { "select id from family_member_access" }
    "#;
    assert!(sql_label_filters(other).is_empty(), "{:#?}", sql_label_filters(other));
}

/// The migrations rule reads the views and functions the database holds at the end: a definition
/// a later migration drops or defines again no longer counts, and a live one that filters a relative
/// on its labels alone fails (#328 review round 4: `oh_document_is_sensitive` read a held relative's
/// labels without its restriction).
#[test]
fn the_scan_catches_a_live_migration_that_filters_relatives_on_labels() {
    let held = "create function held(doc uuid) returns boolean language sql as $$\n  \
                select exists (select 1 from review_item r where r.document_id = doc\n    \
                and jsonb_array_length(r.payload->'member'->'sensitivity') > 0); -- not the end\n$$;\n";
    let view = "create view v as select m.id from family_member m where cardinality(m.sensitivity) = 0;\n";
    let migrations = |files: &[(&str, &str)]| -> Vec<(String, String)> {
        files
            .iter()
            .map(|(f, s)| ((*f).to_string(), (*s).to_string()))
            .collect()
    };
    let found = migration_label_filters(&migrations(&[("1.sql", held), ("2.sql", view)]));
    assert_eq!(found.len(), 2, "{found:#?}");
    // superseded: dropped, or defined again with the restriction
    let fixed = "create or replace function held(doc uuid) returns boolean language sql as $$\n  \
                 select exists (select 1 from review_item r where r.document_id = doc\n    \
                 and oh_held_is_sensitive(r.payload->'member'))\n$$;\n";
    let found = migration_label_filters(&migrations(&[
        ("1.sql", held),
        ("2.sql", view),
        ("3.sql", "drop view v;\n"),
        ("4.sql", fixed),
    ]));
    assert!(found.is_empty(), "{found:#?}");
}
