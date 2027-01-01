//! Source-scan guard: every non-test query that looks up a `document` row by `blob_sha256` must
//! go through the cycle-family helpers in `ownhealth_core::documents` (`find_by_blob`,
//! `find_ids_by_blob_any_profile`) or explicitly include `(doc_type is not distinct from 'cycle')`
//! as a standalone top-level `AND` conjunct in its `WHERE` clause (never inside an `OR` or grouped
//! with other predicates) so cycle CSV originals and ordinary documents never collide on
//! `(profile_id, blob_sha256)`.
//!
//! Known limits: this scanner inspects individual Rust string literals and therefore cannot see
//! SQL assembled across multiple literals or built dynamically via `format!`. It also does not
//! recognize wrapped digest expressions like `$1 = encode(blob_sha256,'hex')`, CTE bodies with
//! parentheses before `from document`, or `using (blob_sha256)` joins. In particular,
//! `ownhealth-core/src/blobs.rs:1227` (`holders_query`) intentionally builds a cross-family
//! `document` blob-holder query so blob unlinking checks whether any document in either family
//! still holds a file.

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

/// Blank out only `#[cfg(test)] mod tests { ... }` blocks (preserving newlines so 1-based line
/// numbers stay exact) so `#[cfg(test)]` helper items in the middle of a file AND any production
/// items placed after `mod tests` are still scanned.
fn production_source(src: &str) -> String {
    static MOD_TESTS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\s*#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+tests\b")
            .expect("valid mod tests regex")
    });
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = bytes.to_vec();
    let mut search_from = 0usize;
    while let Some(m) = MOD_TESTS_RE.find(&src[search_from..]) {
        let start = search_from + m.start();
        let mut i = search_from + m.end();
        // Find opening `{` (or `;` for an out-of-line `mod tests;`).
        while i < len && bytes[i] != b'{' && bytes[i] != b';' {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b';' {
            let end = i + 1;
            for b in &mut out[start..end] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
            search_from = end;
            continue;
        }
        // Brace-balance `{ ... }`, skipping comments, char literals, raw strings, and strings.
        let mut depth = 1usize;
        i += 1;
        while i < len && depth > 0 {
            if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                let mut cdepth = 1usize;
                i += 2;
                while i < len && cdepth > 0 {
                    if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        cdepth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        cdepth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            } else if bytes[i] == b'b'
                && i + 1 < len
                && bytes[i + 1] == b'\''
                && (i == 0 || !is_ident_byte(bytes[i - 1]))
            {
                i += 2;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if bytes[i] == b'\'' {
                if i + 1 < len && bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < len && bytes[j] != b'\n' {
                        if bytes[j] == b'\'' {
                            i = j + 1;
                            break;
                        }
                        j += 1;
                    }
                    if i != j + 1 {
                        i += 1;
                    }
                } else if let Some(ch) = src[i + 1..].chars().next()
                    && ch != '\n'
                    && ch != '\''
                    && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
                {
                    i = i + 1 + ch.len_utf8() + 1;
                } else {
                    i += 1;
                }
            } else if let Some(r_pos) = raw_string_r_pos(bytes, i)
                && let Some(end) = skip_raw_string(bytes, r_pos)
            {
                i = end;
            } else if bytes[i] == b'"' {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if bytes[i] == b'{' {
                depth += 1;
                i += 1;
            } else if bytes[i] == b'}' {
                depth -= 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        for b in &mut out[start..i] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        search_from = i;
    }
    String::from_utf8(out).expect("valid utf-8 after blanking mod tests")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn raw_string_r_pos(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] == b'r' && (i == 0 || !is_ident_byte(bytes[i - 1])) {
        Some(i)
    } else if matches!(bytes[i], b'b' | b'c')
        && i + 1 < bytes.len()
        && bytes[i + 1] == b'r'
        && (i == 0 || !is_ident_byte(bytes[i - 1]))
    {
        Some(i + 1)
    } else {
        None
    }
}

fn skip_raw_string(bytes: &[u8], r_pos: usize) -> Option<usize> {
    let len = bytes.len();
    let mut j = r_pos + 1;
    while j < len && bytes[j] == b'#' {
        j += 1;
    }
    if j >= len || bytes[j] != b'"' {
        return None;
    }
    let hashes = j - (r_pos + 1);
    let mut i = j + 1;
    while i < len {
        if bytes[i] == b'"' && i + 1 + hashes <= len && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#') {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(len)
}

/// Extract Rust string literals (normal `"..."` and raw `r"..."` / `r#"..."#`, including `b`/`c`
/// prefixes) with their 1-based starting line number, skipping line/block comments and char/byte
/// literals (`'"'`, `b'"'`, `'\''`, etc.) so a quote inside a char literal never desynchronizes
/// the scanner.
fn string_literals(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1usize;

    while i < len {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        // Skip line comments.
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip block comments (including nested `/* ... */`).
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Skip byte character literals: `b'...'`.
        if bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'\'' && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            i += 2;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }
        // Skip character literals (`'a'`, `'"'`, `'\''`, `'\u{22}'`, etc.) without eating lifetimes
        // like `'a` or `'static`.
        if bytes[i] == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < len && bytes[j] != b'\n' {
                    if bytes[j] == b'\'' {
                        i = j + 1;
                        break;
                    }
                    j += 1;
                }
                if i == j + 1 {
                    continue;
                }
            } else if let Some(ch) = src[i + 1..].chars().next()
                && ch != '\n'
                && ch != '\''
                && bytes.get(i + 1 + ch.len_utf8()) == Some(&b'\'')
            {
                i = i + 1 + ch.len_utf8() + 1;
                continue;
            }
            i += 1;
            continue;
        }
        // Raw string literals: `r"..."`, `r#"..."#`, `br"..."`, `br#"..."#`, `cr"..."`, `cr#"..."#`.
        if let Some(r_pos) = raw_string_r_pos(bytes, i) {
            let mut j = r_pos + 1;
            while j < len && bytes[j] == b'#' {
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let hashes = j - (r_pos + 1);
                let start_line = line;
                i = j + 1;
                let mut buf = String::new();
                while i < len {
                    if bytes[i] == b'"'
                        && i + 1 + hashes <= len
                        && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        i += 1 + hashes;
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
        }
        // Normal string literals (`"..."`, `b"..."`, `c"..."`).
        if bytes[i] == b'"' {
            let start_line = line;
            i += 1;
            let mut buf = String::new();
            while i < len {
                if bytes[i] == b'\\' {
                    if i + 1 < len && bytes[i + 1] == b'\n' {
                        line += 1;
                        i += 2;
                        while i < len && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        continue;
                    }
                    if i + 1 < len {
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
    "select",
];

fn document_aliases(norm: &str) -> HashSet<String> {
    static DOC_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"\b(?:from|join)\s+(?:(?:"?public"?\.)?(?:"document"|document\b))(?:\s+(?:as\s+)?([a-z_][a-z0-9_]*)\b)?"#,
        )
        .expect("valid doc alias regex")
    });
    static CTE_DOC_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?:\bwith\s+(?:recursive\s+)?|,\s*)([a-z_][a-z0-9_]*)\s*(?:\([^)]*\))?\s+as\s*\([^)]*\bfrom\s+(?:(?:"?public"?\.)?(?:"document"|document\b))"#,
        )
        .expect("valid cte doc regex")
    });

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

    // Collect CTEs whose body reads from `document`, plus any aliases bound to those CTEs.
    let mut cte_names = Vec::new();
    for cap in CTE_DOC_RE.captures_iter(norm) {
        if let Some(m) = cap.get(1) {
            let name = m.as_str().to_string();
            aliases.insert(name.clone());
            cte_names.push(name);
        }
    }
    for cte in cte_names {
        let pat = format!(
            r"\b(?:from|join)\s+{}\b(?:\s+(?:as\s+)?([a-z_][a-z0-9_]*)\b)?",
            regex::escape(&cte)
        );
        if let Ok(re) = Regex::new(&pat) {
            for cap in re.captures_iter(norm) {
                if let Some(m) = cap.get(1) {
                    let candidate = m.as_str();
                    if !SQL_KEYWORDS.contains(&candidate) {
                        aliases.insert(candidate.to_string());
                    }
                }
            }
        }
    }
    aliases
}

/// Extract the aliases used in `blob_sha256` lookup predicates inside `clause` that belong to
/// `document` (either `None` for unqualified `blob_sha256` or `Some(alias)` when `alias` is in
/// `doc_aliases`).
fn document_blob_lookup_aliases(clause: &str, doc_aliases: &HashSet<String>) -> Vec<Option<String>> {
    static FWD_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:(\b\w+)\.)?blob_sha256\s*(?:=|in\b|is\s+(?:not\s+)?distinct\s+from\b)")
            .expect("valid forward blob regex")
    });
    static REV_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:=|is\s+(?:not\s+)?distinct\s+from)\s*(?:(\w+)\.)?blob_sha256\b")
            .expect("valid reversed blob regex")
    });
    static TUPLE_FWD_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\([^)]*(?:(\b\w+)\.)?blob_sha256[^)]*\)\s*(?:=|in\b|is\s+(?:not\s+)?distinct\s+from\b)")
            .expect("valid tuple forward blob regex")
    });
    static TUPLE_REV_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:=|is\s+(?:not\s+)?distinct\s+from)\s*\([^)]*(?:(\b\w+)\.)?blob_sha256[^)]*\)")
            .expect("valid tuple reversed blob regex")
    });

    let mut found = Vec::new();
    for re in [&*FWD_RE, &*REV_RE, &*TUPLE_FWD_RE, &*TUPLE_REV_RE] {
        for cap in re.captures_iter(clause) {
            match cap.get(1) {
                None => found.push(None),
                Some(alias) if doc_aliases.contains(alias.as_str()) => found.push(Some(alias.as_str().to_string())),
                Some(_) => {}
            }
        }
    }
    found
}

/// Split a single query block on top-level set operators (`UNION`, `INTERSECT`, `EXCEPT`) at
/// paren depth 0 outside SQL single-quoted strings so a family predicate in one branch can never
/// satisfy an unguarded `blob_sha256` lookup in another branch.
fn split_set_op_branches(block: &str) -> Vec<String> {
    const SET_OPS: &[&[u8]] = &[b"union", b"intersect", b"except"];
    let bytes = block.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => i = skip_sql_quoted(bytes, i, b'\''),
            b'"' => i = skip_sql_quoted(bytes, i, b'"'),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 => {
                if let Some(kw) = SET_OPS.iter().find(|kw| keyword_at(bytes, i, kw)) {
                    parts.push(block[start..i].trim().to_string());
                    i += kw.len();
                    start = i;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    parts.push(block[start..].trim().to_string());
    parts
}

/// Split `norm` into each query block's own top-level SQL (with nested `(select ...)` subqueries
/// blanked out in the outer block and returned as their own blocks, and `UNION`/`INTERSECT`/
/// `EXCEPT` branches split) so a family predicate inside an unrelated subquery or set-op branch
/// can never satisfy a `blob_sha256` lookup in another block.
fn query_blocks(norm: &str) -> Vec<String> {
    static SUBQUERY_START_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\(\s*select\b").expect("valid subquery start regex"));

    let mut blocks = Vec::new();
    let mut outer = String::with_capacity(norm.len());
    let bytes = norm.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'('
            && let Some(m) = SUBQUERY_START_RE.find(&norm[i..])
            && m.start() == 0
        {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'(' {
                    depth += 1;
                } else if bytes[j] == b')' {
                    depth -= 1;
                }
                j += 1;
            }
            let inner = &norm[i + 1..j.saturating_sub(1)];
            blocks.extend(query_blocks(inner));
            outer.push_str("( )");
            i = j;
            continue;
        }
        outer.push(bytes[i] as char);
        i += 1;
    }
    blocks.extend(split_set_op_branches(&outer));
    blocks
}

/// Strip one pair of matching outer parentheses when they wrap the entire expression.
fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        s = s.trim();
        let bytes = s.as_bytes();
        if bytes.len() < 2 || bytes[0] != b'(' || bytes[bytes.len() - 1] != b')' {
            return s;
        }
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 && idx + 1 < bytes.len() {
                    wraps_all = false;
                    break;
                }
            }
        }
        if wraps_all && depth == 0 {
            s = &s[1..bytes.len() - 1];
        } else {
            return s;
        }
    }
}

/// Advance past a SQL quoted token (`'...'` with `''` escapes, or `"..."` with `""` escapes).
fn skip_sql_quoted(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn keyword_at(bytes: &[u8], i: usize, kw: &[u8]) -> bool {
    let end = i + kw.len();
    end <= bytes.len()
        && &bytes[i..end] == kw
        && (i == 0 || !is_ident_byte(bytes[i - 1]))
        && (end == bytes.len() || !is_ident_byte(bytes[end]))
}

/// Trim trailing SQL clauses (`ORDER BY`, `GROUP BY`, `LIMIT`, `FOR UPDATE`, `RETURNING`, etc.)
/// after the `WHERE` predicate at paren depth 0 outside SQL string literals.
fn strip_trailing_clauses(where_clause: &str) -> &str {
    const TRAILING: &[&[u8]] = &[
        b"order",
        b"group",
        b"having",
        b"limit",
        b"offset",
        b"for",
        b"union",
        b"intersect",
        b"except",
        b"returning",
    ];
    let bytes = where_clause.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => i = skip_sql_quoted(bytes, i, b'\''),
            b'"' => i = skip_sql_quoted(bytes, i, b'"'),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b';' if depth == 0 => return where_clause[..i].trim(),
            _ if depth == 0 && TRAILING.iter().any(|kw| keyword_at(bytes, i, kw)) => {
                return where_clause[..i].trim();
            }
            _ => i += 1,
        }
    }
    where_clause.trim()
}

/// Split a `WHERE` predicate into its top-level `AND` conjuncts (paren depth 0, outside SQL string
/// literals). Returns `None` if any top-level `OR` is present, treating the lookup as unguarded.
fn top_level_and_conjuncts(expr: &str) -> Option<Vec<&str>> {
    let bytes = expr.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => i = skip_sql_quoted(bytes, i, b'\''),
            b'"' => i = skip_sql_quoted(bytes, i, b'"'),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && keyword_at(bytes, i, b"or") => return None,
            _ if depth == 0 && keyword_at(bytes, i, b"and") => {
                parts.push(expr[start..i].trim());
                i += 3;
                start = i;
            }
            _ => i += 1,
        }
    }
    parts.push(expr[start..].trim());
    Some(parts)
}

fn has_where_family_predicate_for_alias(block: &str, lookup_alias: Option<&str>) -> bool {
    static WHERE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bwhere\b").expect("valid where regex"));
    static FAMILY_CONJUNCT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^\(?\s*(?:([a-z_][a-z0-9_]*)\.)?doc_type\s+is\s+not\s+distinct\s+from\s+'cycle'\s*\)?(?:\s*=\s*(?:true|false|\$\d+))?$",
        )
        .expect("valid family conjunct regex")
    });

    let Some(where_match) = WHERE_RE.find(block) else {
        return false;
    };
    let where_predicate = strip_trailing_clauses(&block[where_match.end()..]);
    let Some(conjuncts) = top_level_and_conjuncts(where_predicate) else {
        return false;
    };
    conjuncts.into_iter().any(|conjunct| {
        let bare = strip_outer_parens(conjunct);
        FAMILY_CONJUNCT_RE.captures(bare).is_some_and(|cap| {
            let doc_alias = cap.get(1).map(|m| m.as_str());
            match (lookup_alias, doc_alias) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
        })
    })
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

    let doc_aliases = document_aliases(&norm);
    for block in query_blocks(&norm) {
        let in_conflict = block.contains("on conflict") && block.contains("blob_sha256");
        let lookup_slice = WHERE_OR_ON_RE.find(&block).map(|m| &block[m.start()..]).unwrap_or("");
        let lookup_aliases = document_blob_lookup_aliases(lookup_slice, &doc_aliases);

        if in_conflict && !has_where_family_predicate_for_alias(&block, None) {
            return true;
        }
        for alias in lookup_aliases {
            if !has_where_family_predicate_for_alias(&block, alias.as_deref()) {
                return true;
            }
        }
    }
    false
}

/// Only the helper functions' own SQL literals in `ownhealth-core/src/documents.rs` are exempt,
/// never the whole file.
const EXEMPT_DOCUMENTS_LITERALS: &[&str] = &[
    // `find_ids_by_blob_any_profile` intentionally spans all profiles and families for
    // operator error reporting when sealing plain files.
    "select id from document where blob_sha256 = $1 order by id limit $2",
    // `store_document` uses targetless `on conflict do nothing` right after `find_by_blob`
    // (matching `document_profile_blob`, the only non-PK unique index on `document`).
    "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, pages, doc_type, source_id, derived_from) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) on conflict do nothing returning id",
    // `upload_digests` asks for every file with one of these digests, of each family, and `files_open`
    // then decides for each file by its own scope. It answers with digests only.
    "select id, encode(blob_sha256, 'hex') from document where profile_id = $1 and encode(blob_sha256, 'hex') = any($2)",
];

fn is_exempt_helper_literal(rel: &str, sql: &str) -> bool {
    if rel != "ownhealth-core/src/documents.rs" {
        return false;
    }
    let norm = normalize_sql(sql);
    EXEMPT_DOCUMENTS_LITERALS.contains(&norm.as_str())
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
        for (line, lit) in string_literals(&production_source(&content)) {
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
fn documents_rs_exempt_literals_are_extracted_past_char_literals() {
    let docs_path = workspace_crates_dir().join("ownhealth-core/src/documents.rs");
    let content = fs::read_to_string(&docs_path).expect("read documents.rs");
    let prod = production_source(&content);
    let extracted: Vec<String> = string_literals(&prod)
        .into_iter()
        .map(|(_, s)| normalize_sql(&s))
        .collect();

    for exempt in EXEMPT_DOCUMENTS_LITERALS {
        assert!(
            extracted.iter().any(|s| s == exempt),
            "string_literals failed to extract exempt literal from documents.rs (char literal desync?): {exempt}"
        );
    }

    // A planted unguarded lookup below line 635 (past `'"'` / `b'"'`) must be extracted and flagged.
    let planted = format!(
        "{prod}\nfn planted_below_line_635() {{ let _q = \"select id from document where blob_sha256 = $1\"; }}\n"
    );
    let flagged = string_literals(&planted).into_iter().any(|(_, lit)| {
        !is_exempt_helper_literal("ownhealth-core/src/documents.rs", &lit) && is_unguarded_document_blob_lookup(&lit)
    });
    assert!(
        flagged,
        "guard failed to flag a planted unguarded lookup below line 635 in documents.rs"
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
        (
            "family filter joined with OR",
            "select id from document where blob_sha256 = $1 or (doc_type is not distinct from 'cycle') = false",
        ),
        (
            "family filter followed by OR",
            "select id from document where (doc_type is not distinct from 'cycle') = false or blob_sha256 = $1",
        ),
        (
            "OR branch without family filter while another OR branch has it",
            "SELECT id FROM document WHERE blob_sha256 = $1 OR (profile_id = $2 AND (doc_type IS NOT DISTINCT FROM 'cycle') = false)",
        ),
        (
            "nested OR inside AND conjunct",
            "SELECT id FROM document WHERE blob_sha256 = $1 AND (profile_id = $2 OR (doc_type IS NOT DISTINCT FROM 'cycle') = false)",
        ),
        (
            "top-level OR even when family predicate is ANDed in one branch",
            "select id from document where (blob_sha256 = $1 and (doc_type is not distinct from 'cycle') = false) or profile_id = $2",
        ),
        (
            "family predicate parenthesised together with another term",
            "select id from document where blob_sha256 = $1 and (profile_id = $2 and (doc_type is not distinct from 'cycle') = false)",
        ),
        (
            "top-level OR with mixed AND precedence",
            "select id from document where blob_sha256 = $1 or profile_id = $2 and (doc_type is not distinct from 'cycle') = false",
        ),
        (
            "UNION ALL where only second branch has family predicate",
            "select id from document where blob_sha256 = $1 union all select id from document where (doc_type is not distinct from 'cycle') = false",
        ),
        (
            "UNION ALL where only first branch has family predicate",
            "select id from document where (doc_type is not distinct from 'cycle') = false union all select id from document where blob_sha256 = $1",
        ),
        (
            "double-quoted union identifier as table alias",
            r#"select "union".id from document as "union" where "union".blob_sha256 = $1"#,
        ),
        (
            "double-quoted identifier with doubled-quote escape",
            r#"select "a""union""b".id from document as "a""union""b" where "a""union""b".blob_sha256 = $1"#,
        ),
        (
            "CTE alias over document",
            "with docs as (select id, blob_sha256 from document) select d.id from docs d where d.blob_sha256 = $1",
        ),
        (
            "IS NOT DISTINCT FROM comparison",
            "select id from document where blob_sha256 is not distinct from $1",
        ),
        (
            "tuple comparison",
            "select id from document where (profile_id, blob_sha256) = ($1, $2)",
        ),
        (
            "family predicate only in unrelated subquery",
            "select d.id from document d where d.blob_sha256 = $1 and exists (select 1 from document other where other.id = $2 and (other.doc_type is not distinct from 'cycle') = false)",
        ),
        (
            "family predicate on different document alias",
            "select d.id from document d join document other on other.id = d.derived_from where d.blob_sha256 = $1 and (other.doc_type is not distinct from 'cycle') = false",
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
            "guarded with trailing ORDER BY",
            "select d.id from document d where d.blob_sha256 = $1 and (d.doc_type is not distinct from 'cycle') = false order by d.id",
        ),
        (
            "find_by_blob helper query",
            "select id, status from document where coalesce(profile_id, household_id) = coalesce($1, $2) and blob_sha256 = $3 and (doc_type is not distinct from 'cycle') = $4",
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

    // Char literals (`'"'`, `b'"'`) and raw strings (`r#"..."#`) must be scanned cleanly.
    let char_and_raw_sample = r####"
fn quotes<'a>(s: &'a str) -> bool {
    let _c = '"';
    let _b = b'"';
    let _q = r#"select id from document where blob_sha256 = $1"#;
    s.is_empty()
}
"####;
    let lits = string_literals(char_and_raw_sample);
    assert!(
        lits.iter().any(|(_, s)| is_unguarded_document_blob_lookup(s)),
        "scanner must skip char/byte literals and extract raw strings: {lits:?}"
    );

    // `production_source` must blank ONLY `#[cfg(test)] mod tests { ... }`, preserving line numbers
    // and continuing to scan production items placed AFTER the test module even when `mod tests`
    // contains raw strings with quotes and unbalanced braces.
    let sample = r####"
fn before() {}

#[cfg(test)]
fn test_only_helper() {}

fn production_after_helper() {
    let _q = "select id from document where blob_sha256=$1";
}

#[cfg(test)]
mod tests {
    const S: &str = r#"{"x":"{"}"#;
    fn ignored() {
        let _q = "select id from document where blob_sha256 = $1";
    }
}

fn production_after_mod_tests() {
    let _q = "select id from document where blob_sha256 = $2";
}
"####;
    let prod = production_source(sample);
    assert!(
        prod.contains("production_after_helper"),
        "production_source cut prematurely at #[cfg(test)] fn"
    );
    assert!(
        !prod.contains("fn ignored()"),
        "production_source failed to blank #[cfg(test)] mod tests"
    );
    assert!(
        prod.contains("production_after_mod_tests"),
        "production_source dropped production code after #[cfg(test)] mod tests"
    );
    let post_test_lits = string_literals(&prod);
    assert!(
        post_test_lits
            .iter()
            .any(|(line, s)| *line == 20 && s.contains("blob_sha256 = $2") && is_unguarded_document_blob_lookup(s)),
        "production lookup after mod tests must keep its exact line number and be flagged: {post_test_lits:?}"
    );
}
