//! Source-scan guard: every non-test query that looks up a `document` row by `blob_sha256` must
//! go through the cycle-family helpers in `ownhealth_core::documents` (`find_by_blob`,
//! `find_ids_by_blob_any_profile`) or explicitly filter on `(doc_type is not distinct from 'cycle')`
//! in its `WHERE` clause so cycle CSV originals and ordinary documents never collide on
//! `(profile_id, blob_sha256)`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

fn workspace_crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Strip only the `#[cfg(test)] mod tests` block onward so `#[cfg(test)]` helper items in the
/// middle of a file (e.g. `blobs.rs`, `cgm_csv.rs`, `backup.rs`) never hide production code below
/// them.
fn production_source(src: &str) -> &str {
    static MOD_TESTS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+tests\b")
            .expect("valid mod tests regex")
    });
    MOD_TESTS_RE.find(src).map_or(src, |m| &src[..m.start()])
}

/// Extract double-quoted Rust string literals (handling `\"` escapes and `\` line continuations)
/// with their 1-based starting line number.
fn string_literals(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        // Skip line comments.
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'"' {
            let start_line = line;
            i += 1;
            let mut buf = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        line += 1;
                        i += 2;
                        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        continue;
                    }
                    if i + 1 < bytes.len() {
                        buf.push(bytes[i + 1] as char);
                        i += 2;
                        continue;
                    }
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    buf.push(' ');
                } else {
                    buf.push(bytes[i] as char);
                }
                i += 1;
            }
            out.push((start_line, buf));
            continue;
        }
        i += 1;
    }
    out
}

fn normalize_sql(sql: &str) -> String {
    sql.to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn document_aliases(norm: &str) -> HashSet<String> {
    static DOC_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\b(?:from|join)\s+(?:(?:"?public"?\.)?(?:"document"|document\b))(?:\s+(?:as\s+)?([a-z_][a-z0-9_]*)\b)?"#,
        )
        .expect("valid doc alias regex")
    });
    const SQL_KEYWORDS: &[&str] = &[
        "where",
        "join",
        "left",
        "right",
        "inner",
        "outer",
        "cross",
        "full",
        "on",
        "order",
        "group",
        "limit",
        "offset",
        "having",
        "union",
        "intersect",
        "except",
        "returning",
        "for",
        "set",
        "values",
        "and",
        "or",
    ];
    let mut aliases = HashSet::new();
    aliases.insert("document".to_string());
    for cap in DOC_ALIAS_RE.captures_iter(norm) {
        if let Some(m) = cap.get(1) {
            let candidate = m.as_str();
            if !SQL_KEYWORDS.contains(&candidate) {
                aliases.insert(candidate.to_string());
            }
        }
    }
    aliases
}

fn has_document_blob_lookup(clause: &str, doc_aliases: &HashSet<String>) -> bool {
    static FWD_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:(\b\w+)\.)?blob_sha256\s*(?:=|in\b)").expect("valid forward blob regex"));
    static REV_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"=\s*(?:(\w+)\.)?blob_sha256\b").expect("valid reversed blob regex"));

    for cap in FWD_RE.captures_iter(clause) {
        match cap.get(1) {
            None => return true,
            Some(alias) if doc_aliases.contains(alias.as_str()) => return true,
            Some(_) => {}
        }
    }
    for cap in REV_RE.captures_iter(clause) {
        match cap.get(1) {
            None => return true,
            Some(alias) if doc_aliases.contains(alias.as_str()) => return true,
            Some(_) => {}
        }
    }
    false
}

fn has_where_family_predicate(norm: &str) -> bool {
    static WHERE_FAMILY_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bwhere\b.*\b(?:[a-z_][a-z0-9_]*\.)?doc_type\s+is\s+not\s+distinct\s+from\s+'cycle'")
            .expect("valid where family regex")
    });
    WHERE_FAMILY_RE.is_match(norm)
}

fn is_unguarded_document_blob_lookup(sql: &str) -> bool {
    static TOUCHES_DOC_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b(?:from|join|into)\s+(?:(?:"?public"?\.)?(?:"document"|document\b))"#)
            .expect("valid touches_doc regex")
    });
    static WHERE_OR_ON_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:where|on)\b").expect("valid where/on regex"));

    let norm = normalize_sql(sql);
    if !norm.contains("blob_sha256") {
        return false;
    }
    if !TOUCHES_DOC_RE.is_match(&norm) {
        return false;
    }

    let in_conflict = norm.contains("on conflict") && norm.contains("blob_sha256");
    let doc_aliases = document_aliases(&norm);

    // Check `WHERE` / `JOIN ... ON` predicates so a `SELECT` boolean projection on a PK-fetched
    // row (e.g. `derived_wearables.rs`) is only treated as a lookup when `blob_sha256` actually
    // filters or joins rows.
    let lookup_slice = WHERE_OR_ON_RE.find(&norm).map(|m| &norm[m.start()..]).unwrap_or("");
    let in_predicate = has_document_blob_lookup(lookup_slice, &doc_aliases);

    if !in_predicate && !in_conflict {
        return false;
    }
    if has_where_family_predicate(&norm) {
        return false;
    }
    true
}

/// Only the helper functions' own SQL literals in `ownhealth-core/src/documents.rs` are exempt,
/// never the whole file.
fn is_exempt_helper_literal(rel: &str, sql: &str) -> bool {
    if rel != "ownhealth-core/src/documents.rs" {
        return false;
    }
    const EXEMPT_NORMALIZED: &[&str] = &[
        // `find_ids_by_blob_any_profile` intentionally spans all profiles and families for
        // operator error reporting when sealing plain files.
        "select id from document where blob_sha256 = $1 order by id limit $2",
        // `store_document` uses targetless `on conflict do nothing` right after `find_by_blob`
        // (matching `document_profile_blob`, the only non-PK unique index on `document`).
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, source_id, derived_from) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) on conflict do nothing returning id",
    ];
    let norm = normalize_sql(sql);
    EXEMPT_NORMALIZED.contains(&norm.as_str())
}

#[test]
fn every_document_blob_lookup_uses_the_family_helper() {
    let crates_dir = workspace_crates_dir();
    let mut files = Vec::new();
    for entry in fs::read_dir(&crates_dir).expect("read crates dir").flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut files);
        }
    }
    files.sort();
    assert!(!files.is_empty(), "expected Rust source files under {crates_dir:?}");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&crates_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for (line, lit) in string_literals(production_source(&content)) {
            if is_exempt_helper_literal(&rel, &lit) {
                continue;
            }
            if is_unguarded_document_blob_lookup(&lit) {
                violations.push(format!("{rel}:{line}: {lit}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Document lookups by blob_sha256 must go through ownhealth_core::documents::find_by_blob \
         (or filter by `doc_type is not distinct from 'cycle'` in WHERE):\n{}",
        violations.join("\n")
    );
}

#[test]
fn guard_flags_every_unguarded_lookup_form_and_preserves_code_after_cfg_test_helpers() {
    let bad_forms = [
        ("no-space equality", "select id from document where blob_sha256=$1"),
        ("reversed equality", "select id from document where $1 = blob_sha256"),
        (
            "non-d alias",
            "select doc.id from document doc where doc.blob_sha256 = $1",
        ),
        (
            "non-d alias with AS",
            "select x.id from document as x where $1 = x.blob_sha256",
        ),
        ("IN predicate", "select id from document where blob_sha256 in ($1, $2)"),
        (
            "schema-qualified table",
            "select id from public.document where blob_sha256 = $1",
        ),
        ("quoted table", r#"select id from "document" where blob_sha256 = $1"#),
        (
            "family phrase outside WHERE (SELECT projection)",
            "select (doc_type is not distinct from 'cycle') from document where blob_sha256 = $1",
        ),
        (
            "family phrase outside WHERE (string literal in SELECT)",
            "select 'doc_type is not distinct from ''cycle''' from document where blob_sha256 = $1",
        ),
    ];
    for (label, sql) in bad_forms {
        assert!(
            is_unguarded_document_blob_lookup(sql),
            "guard failed to flag bad form ({label}): {sql}"
        );
    }

    let good_forms = [
        (
            "guarded with WHERE family predicate",
            "select id from document where profile_id = $1 and blob_sha256 = $2 and (doc_type is not distinct from 'cycle') = false",
        ),
        (
            "guarded JOIN ON with WHERE family predicate",
            "select d.id from unnest($1::bytea[]) k(sha) join document d on d.blob_sha256 = k.sha where (d.doc_type is not distinct from 'cycle') = false",
        ),
        (
            "non-document table alias in JOIN",
            "select i.id from source_item i join document d on d.id = i.document_id where i.blob_sha256 = $1",
        ),
    ];
    for (label, sql) in good_forms {
        assert!(
            !is_unguarded_document_blob_lookup(sql),
            "guard falsely flagged good form ({label}): {sql}"
        );
    }

    // `production_source` must NOT cut at `#[cfg(test)] fn helper()`, only at `#[cfg(test)] mod tests`.
    let sample = r#"
fn before() {}

#[cfg(test)]
fn test_only_helper() {}

fn production_after_helper() {
    let _q = "select id from document where blob_sha256=$1";
}

#[cfg(test)]
mod tests {
    fn ignored() {
        let _q = "select id from document where blob_sha256 = $1";
    }
}
"#;
    let prod = production_source(sample);
    assert!(
        prod.contains("production_after_helper"),
        "production_source cut prematurely at #[cfg(test)] fn"
    );
    assert!(
        !prod.contains("fn ignored()"),
        "production_source failed to cut at #[cfg(test)] mod tests"
    );
}
