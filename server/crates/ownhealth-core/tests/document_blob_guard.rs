//! Source-scan guard: every non-test query that looks up a `document` row by `blob_sha256` must
//! go through the cycle-family helpers in `ownhealth_core::documents` (`find_by_blob`,
//! `find_ids_by_blob_any_profile`) or explicitly filter on `(doc_type is not distinct from 'cycle')`
//! so cycle CSV originals and ordinary documents never collide on `(profile_id, blob_sha256)`.

use std::fs;
use std::path::{Path, PathBuf};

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

/// Strip everything from the first `#[cfg(test)]` module onward so unit tests are not scanned.
fn production_source(src: &str) -> &str {
    src.find("#[cfg(test)]").map_or(src, |idx| &src[..idx])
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

fn has_document_blob_equality(clause: &str) -> bool {
    let bytes = clause.as_bytes();
    let needle = b"blob_sha256 =";
    let mut pos = 0;
    while let Some(rel) = clause[pos..].find("blob_sha256 =") {
        let idx = pos + rel;
        // Skip qualified columns belonging to other tables (e.g. `i.blob_sha256 =` on `source_item i`).
        let qualified_other = idx >= 2 && bytes[idx - 1] == b'.' && bytes[idx - 2] != b'd';
        if !qualified_other {
            return true;
        }
        pos = idx + needle.len();
    }
    false
}

fn is_unguarded_document_blob_lookup(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    let norm: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if !norm.contains("blob_sha256") {
        return false;
    }
    let touches_document =
        norm.contains("from document") || norm.contains("join document") || norm.contains("into document");
    if !touches_document {
        return false;
    }
    let in_conflict = norm.contains("on conflict") && norm.contains("blob_sha256");
    let in_equality = has_document_blob_equality(&norm);
    if !in_equality && !in_conflict {
        return false;
    }
    // Allowed: explicitly scoped by the cycle family expression.
    if norm.contains("doc_type is not distinct from 'cycle'") {
        return false;
    }
    true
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
        // The helper definitions themselves live in `ownhealth-core/src/documents.rs`.
        if rel == "ownhealth-core/src/documents.rs" {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for (line, lit) in string_literals(production_source(&content)) {
            if is_unguarded_document_blob_lookup(&lit) {
                violations.push(format!("{rel}:{line}: {lit}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Document lookups by blob_sha256 must go through ownhealth_core::documents::find_by_blob \
         (or filter by `doc_type is not distinct from 'cycle'`):\n{}",
        violations.join("\n")
    );
}
