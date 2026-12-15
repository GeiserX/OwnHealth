//! Three rules of the blob store. Each holds by construction; this file checks that the construction
//! stays whole.
//!
//! - No blob bytes without a claim. Every writer of the store (`put_*`, `rekey`, `land`, `place`)
//!   takes a `blobs::Claim`, which only a claim of the transaction makes. The writers that hold none
//!   use the audited escape `Claim::unclaimed(reason)`, and `ESCAPES` lists each one with its reason:
//!   a new escape, or a new reason, fails here until it is reviewed.
//! - One definition of who holds a blob: `blobs::holders`, built from `BLOB_COLUMNS` and the job
//!   payload shapes. Every registered job kind is either in `JOB_BLOBS`, with the shapes its payload
//!   names a file in, or in `JOBS_WITHOUT_BLOBS`, with the reason it names none. The query sees a live
//!   job of every listed kind and shape.
//! - Only `blobs` unlinks a file of the store: through `unlink_unheld`, which reads the holders
//!   under the removal claim, or the seal job's `retire_plain`. The raw unlinks are private.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use ownhealth_core::blobs::{JOB_BLOBS, JOBS_WITHOUT_BLOBS, JobBlob, holders};
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::jobs::{EnqueueOptions, enqueue, registered_kinds};
use ownhealth_core::testing::TestDb;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex::Regex;
use serde_json::{Value, json};

/// Every write of blob bytes without a claim: the file, the reason, and how many calls give it.
const ESCAPES: &[(&str, &str, usize)] = &[
    ("ownhealth-core/src/testing.rs", "a test writes into its own store", 5),
    (
        "ownhealth-genome/src/synthetic.rs",
        "demo seed: a new household that no other transaction sees",
        3,
    ),
    (
        "ownhealth-inbox/src/email/mod.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ingest-structured/examples/measure_memory.rs",
        "a memory measurement in a throwaway store",
        1,
    ),
    (
        "ownhealth-ingest-structured/src/demo.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ocr/src/demo.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ops/src/backup.rs",
        "a restore into a store that nothing reads yet",
        1,
    ),
    (
        "ownhealth-ops/src/demo_base.rs",
        "demo seed: a new household that no other transaction sees",
        3,
    ),
];

/// The one caller of `BlobStore::retire_plain` outside `blobs`.
const RETIRES_PLAIN: &str = "ownhealth-ops/src/seal.rs";
const BLOBS: &str = "ownhealth-core/src/blobs.rs";

/// The folders of each crate this file reads, the same as `tests/review_lock_guard.rs` reads.
const SOURCE_DIRS: &[&str] = &["src", "examples"];

/// The non-test Rust sources of every crate (`src`, `examples`), by path under `crates/`, with each
/// `#[cfg(test)]` item cut out ([`without_test_items`]) and external modules excluded only when their
/// parent declares them exclusively under `#[cfg(test)]` (or they carry `#![cfg(test)]`), never by
/// filename alone.
fn sources() -> Result<BTreeMap<String, String>> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate lives under server/crates");
    sources_under(crates)
}

fn sources_under(crates: &Path) -> Result<BTreeMap<String, String>> {
    let mut raw: BTreeMap<std::path::PathBuf, String> = BTreeMap::new();
    let mut dirs = Vec::new();
    for entry in fs::read_dir(crates)? {
        let dir = entry?.path();
        if dir.is_dir() {
            dirs.extend(SOURCE_DIRS.iter().map(|sub| dir.join(sub)));
        }
    }
    while let Some(dir) = dirs.pop() {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "rs") {
                raw.insert(path.clone(), fs::read_to_string(&path)?);
            }
        }
    }
    // Find external modules declared under `#[cfg(test)] mod <name>;` vs unconditionally,
    // recursing into inline module bodies with each module's child directory.
    let mut cfg_test_mods: BTreeSet<std::path::PathBuf> = BTreeSet::new();
    let mut prod_mods: BTreeSet<std::path::PathBuf> = BTreeSet::new();
    for (path, src) in &raw {
        let mod_dir = module_child_dir(path);
        if let Ok(tokens) = src.parse::<TokenStream>() {
            collect_external_mods(tokens, &mod_dir, false, &mut cfg_test_mods, &mut prod_mods);
        }
    }
    let test_only_paths: BTreeSet<std::path::PathBuf> = cfg_test_mods.difference(&prod_mods).cloned().collect();
    let mut out = BTreeMap::new();
    for (path, src) in raw {
        if has_inner_cfg_test(&src)
            || test_only_paths
                .iter()
                .any(|excluded| path == *excluded || path.starts_with(excluded))
        {
            continue;
        }
        let name = path.strip_prefix(crates)?.to_string_lossy().into_owned();
        out.insert(name, without_test_items(&src));
    }
    Ok(out)
}

/// Directory where external child modules of `file` live (`foo/mod.rs`, `src/lib.rs`, `src/main.rs`
/// look in their own directory; `foo.rs` looks in `foo/`).
fn module_child_dir(file: &Path) -> std::path::PathBuf {
    let parent = file.parent().unwrap_or_else(|| Path::new(""));
    match file.file_name().and_then(|n| n.to_str()) {
        Some("mod.rs" | "lib.rs" | "main.rs") => parent.to_path_buf(),
        _ => parent.join(file.file_stem().unwrap_or_default()),
    }
}

enum ModBody {
    External,
    Inline(TokenStream),
}

/// Walks `stream` and collects external module paths declared under `#[cfg(test)]` vs
/// unconditionally, recursing into inline `mod <ident> { ... }` bodies using each module's child
/// directory.
fn collect_external_mods(
    stream: TokenStream,
    dir: &Path,
    in_cfg_test: bool,
    cfg_test_mods: &mut BTreeSet<std::path::PathBuf>,
    prod_mods: &mut BTreeSet<std::path::PathBuf>,
) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let in_cfg_test = in_cfg_test || trees_have_inner_cfg_test(&trees);
    let mut i = 0;
    while i < trees.len() {
        if is_cfg_test(&trees, i) {
            let mut j = i + 2;
            // Skip any additional outer attributes before `mod <ident>;` or `mod <ident> { ... }`
            while matches!(
                (trees.get(j), trees.get(j + 1)),
                (Some(TokenTree::Punct(h)), Some(TokenTree::Group(g)))
                    if h.as_char() == '#' && g.delimiter() == Delimiter::Bracket
            ) {
                j += 2;
            }
            if let Some((name, body, next)) = mod_decl(&trees, j) {
                match body {
                    ModBody::External => {
                        cfg_test_mods.insert(dir.join(format!("{name}.rs")));
                        cfg_test_mods.insert(dir.join(&name));
                    }
                    ModBody::Inline(inner) => {
                        collect_external_mods(inner, &dir.join(&name), true, cfg_test_mods, prod_mods);
                    }
                }
                i = next;
                continue;
            }
            i = skip_attributed_item(&trees, i);
            continue;
        }
        if let Some((name, body, next)) = mod_decl(&trees, i) {
            match body {
                ModBody::External => {
                    let target = if in_cfg_test {
                        &mut *cfg_test_mods
                    } else {
                        &mut *prod_mods
                    };
                    target.insert(dir.join(format!("{name}.rs")));
                    target.insert(dir.join(&name));
                }
                ModBody::Inline(inner) => {
                    collect_external_mods(inner, &dir.join(&name), in_cfg_test, cfg_test_mods, prod_mods);
                }
            }
            i = next;
            continue;
        }
        i += 1;
    }
}

fn mod_decl(trees: &[TokenTree], mut i: usize) -> Option<(String, ModBody, usize)> {
    if let Some(TokenTree::Ident(id)) = trees.get(i)
        && id == "pub"
    {
        i += 1;
        if let Some(TokenTree::Group(g)) = trees.get(i)
            && g.delimiter() == Delimiter::Parenthesis
        {
            i += 1;
        }
    }
    let Some(TokenTree::Ident(kw)) = trees.get(i) else {
        return None;
    };
    if kw != "mod" {
        return None;
    }
    let Some(TokenTree::Ident(name)) = trees.get(i + 1) else {
        return None;
    };
    match trees.get(i + 2) {
        Some(TokenTree::Punct(semi)) if semi.as_char() == ';' => Some((name.to_string(), ModBody::External, i + 3)),
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => {
            Some((name.to_string(), ModBody::Inline(g.stream()), i + 3))
        }
        _ => None,
    }
}

fn skip_attributed_item(trees: &[TokenTree], start: usize) -> usize {
    let mut j = start + 2;
    while let Some(tree) = trees.get(j) {
        match tree {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => return j + 1,
            TokenTree::Punct(p) if p.as_char() == ';' => return j + 1,
            _ => j += 1,
        }
    }
    trees.len()
}

fn trees_have_inner_cfg_test(trees: &[TokenTree]) -> bool {
    for i in 0..trees.len().saturating_sub(2) {
        if let (Some(TokenTree::Punct(hash)), Some(TokenTree::Punct(bang)), Some(TokenTree::Group(attr))) =
            (trees.get(i), trees.get(i + 1), trees.get(i + 2))
            && hash.as_char() == '#'
            && bang.as_char() == '!'
            && attr.delimiter() == Delimiter::Bracket
            && attr.stream().to_string().split_whitespace().collect::<String>() == "cfg(test)"
        {
            return true;
        }
    }
    false
}

fn has_inner_cfg_test(source: &str) -> bool {
    let Ok(tokens) = source.parse::<TokenStream>() else {
        return false;
    };
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    trees_have_inner_cfg_test(&trees)
}

/// `source` with each item under a `#[cfg(test)]` attribute cut out, and only that item: a test module,
/// function, impl or statement, from the attribute to its body's closing brace or its `;`. The code after
/// it stays in view. The attribute is found in the Rust tokens (`proc_macro2`), never in the text, so the
/// words `#[cfg(test)]` in a comment, a doc comment or a string cut nothing. A source the lexer refuses
/// is kept whole: the scans then read more, never less.
fn without_test_items(source: &str) -> String {
    let Ok(tokens) = source.parse::<TokenStream>() else {
        return source.to_string();
    };
    let mut cuts = Vec::new();
    test_items(tokens, &mut cuts);
    // each line's first byte, to turn a span's line and column (in characters) into a byte offset
    let lines: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let offset = |at: proc_macro2::LineColumn| -> usize {
        let start = lines.get(at.line.saturating_sub(1)).copied().unwrap_or(source.len());
        source[start..]
            .char_indices()
            .nth(at.column)
            .map_or(source.len(), |(i, _)| start + i)
    };
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for (from, to) in cuts {
        let (from, to) = (offset(from), offset(to));
        if from < last {
            continue;
        }
        out.push_str(&source[last..from]);
        last = to;
    }
    out.push_str(&source[last..]);
    out
}

/// The spans of every item under `#[cfg(test)]` in `stream` and in its groups, in source order: from the
/// attribute's `#` to the end of the item's first brace group, or of its `;`. A match arm (a `=>` before
/// either) ends with its body: a brace group right after the `=>`, or else the arm's `,` (the end of the
/// group when it has none), so the arms after it stay.
fn test_items(stream: TokenStream, cuts: &mut Vec<(proc_macro2::LineColumn, proc_macro2::LineColumn)>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < trees.len() {
        if is_cfg_test(&trees, i) {
            let start = trees[i].span().start();
            let mut j = i + 2;
            let mut arm = false;
            let end = loop {
                match trees.get(j) {
                    None => break trees[trees.len() - 1].span().end(),
                    Some(TokenTree::Punct(_)) if !arm && is_fat_arrow(&trees, j) => {
                        arm = true;
                        j += 2;
                        if let Some(TokenTree::Group(g)) = trees.get(j)
                            && g.delimiter() == Delimiter::Brace
                        {
                            break g.span().end();
                        }
                    }
                    Some(TokenTree::Group(g)) if !arm && g.delimiter() == Delimiter::Brace => break g.span().end(),
                    Some(TokenTree::Punct(p)) if !arm && p.as_char() == ';' => break p.span().end(),
                    Some(TokenTree::Punct(p)) if arm && p.as_char() == ',' => break p.span().end(),
                    Some(_) => j += 1,
                }
            };
            cuts.push((start, end));
            i = j + 1;
            continue;
        }
        if let TokenTree::Group(g) = &trees[i] {
            test_items(g.stream(), cuts);
        }
        i += 1;
    }
}

/// Whether `trees[i..]` starts with `=>`: a `=` joined to a `>`.
fn is_fat_arrow(trees: &[TokenTree], i: usize) -> bool {
    matches!(
        (trees.get(i), trees.get(i + 1)),
        (Some(TokenTree::Punct(eq)), Some(TokenTree::Punct(gt)))
            if eq.as_char() == '=' && eq.spacing() == proc_macro2::Spacing::Joint && gt.as_char() == '>'
    )
}

/// Whether `trees[i..]` starts with the outer attribute `#[cfg(test)]`.
fn is_cfg_test(trees: &[TokenTree], i: usize) -> bool {
    let (Some(TokenTree::Punct(hash)), Some(TokenTree::Group(attr))) = (trees.get(i), trees.get(i + 1)) else {
        return false;
    };
    hash.as_char() == '#'
        && attr.delimiter() == Delimiter::Bracket
        && attr.stream().to_string().split_whitespace().collect::<String>() == "cfg(test)"
}

/// The escapes of `sources`: (file, reason) to count. Every use of the word `unclaimed` outside a
/// comment line and its definition counts, whatever path or alias names it: a call whose reason is not a
/// string literal, or a use that is no call (a function pointer), counts under the reason
/// "not a literal", which no entry has.
fn escapes(sources: &BTreeMap<String, String>) -> Result<BTreeMap<(String, String), usize>> {
    let word = Regex::new(r"\bunclaimed\b")?;
    // a comment line; a comment after code stays, so a mention there counts too
    let comment = Regex::new(r"(?m)^\s*//.*$")?;
    let literal = Regex::new(r#"^\s*\(\s*"((?:[^"\\]|\\.)*)"\s*,?\s*\)"#)?;
    let mut out = BTreeMap::new();
    for (file, source) in sources {
        let code = comment.replace_all(source, "");
        for found in word.find_iter(&code) {
            if code[..found.start()].trim_end().ends_with("fn") {
                continue;
            }
            let reason = literal
                .captures(&code[found.end()..])
                .map_or_else(|| "not a literal".to_string(), |c| c[1].to_string());
            *out.entry((file.clone(), reason)).or_insert(0) += 1;
        }
    }
    Ok(out)
}

#[test]
fn only_the_audited_writers_write_blob_bytes_without_a_claim() -> Result<()> {
    let found = escapes(&sources()?)?;
    let audited: BTreeMap<(String, String), usize> = ESCAPES
        .iter()
        .map(|(file, reason, n)| (((*file).to_string(), (*reason).to_string()), *n))
        .collect();
    assert_eq!(
        found, audited,
        "a write without a claim (Claim::unclaimed) changed: claim the bytes in the transaction that names \
         them (blobs::claim_writes, store_claimed, a lock plan), or review the escape and list it in ESCAPES"
    );
    Ok(())
}

#[test]
fn the_escape_scan_sees_a_new_escape_and_a_changed_reason() -> Result<()> {
    let mut sources = BTreeMap::new();
    sources.insert(
        "a.rs".to_string(),
        "store.write_bytes(&Claim::unclaimed(\"why\"), o, b)?;\nstore.write_bytes(&blobs::Claim::unclaimed(\n    \"why\",\n), o, b)?;\nlet c = Claim::unclaimed(REASON);\n// Claim::unclaimed(\"in a comment\") is none\nuse blobs::Claim as C;\nlet d = C::unclaimed(\"why\");\nlet f = Claim::unclaimed;\npub const fn unclaimed(reason: &str) {}".to_string(),
    );
    let found = escapes(&sources)?;
    assert_eq!(found.get(&("a.rs".to_string(), "why".to_string())), Some(&3));
    assert_eq!(found.get(&("a.rs".to_string(), "not a literal".to_string())), Some(&2));
    assert_eq!(found.values().sum::<usize>(), 5, "{found:?}");
    Ok(())
}

/// A test item is cut out alone: code after an inline test module is still read, braces in its strings,
/// chars and comments do not end it early, an escape a macro wraps counts too, and the words
/// `#[cfg(test)]` in a doc comment, a comment or a string cut nothing.
#[test]
fn the_escape_scan_reads_past_a_test_module_and_into_macros() -> Result<()> {
    let source = r##"
fn before() {}
#[cfg(test)]
mod tests {
    fn t() {
        let a = "}";
        let b = r#"} {"#;
        let c = '}';
        // }
        /* } */
        store.put_bytes(o, b);
    }
}
#[cfg(test)]
use something::Else;
fn after<'a>(x: &'a str) -> char {
    store.write_bytes(&Claim::unclaimed("after a test module"), o, b);
    '{'
}
/// Unlike a #[cfg(test)] writer, this runs in production.
fn production() {
    // a #[cfg(test)] in a comment cuts nothing either
    let _ = "#[cfg(test)]";
    store.write_bytes(&Claim::unclaimed("under a doc comment"), o, b);
}
macro_rules! write_unclaimed {
    ($why:expr) => {
        store.write_bytes(&Claim::unclaimed($why), o, b)
    };
}
fn arms(k: u8) {
    match k {
        #[cfg(test)]
        0 => (),
        1 => {
            let _ = Claim::unclaimed("after a test arm");
        }
        #[cfg(test)]
        2 => {
            let _ = Claim::unclaimed("in a test arm");
        }
        _ => {
            let _ = Claim::unclaimed("after a test arm with a block");
        }
    }
}
"##;
    let mut sources = BTreeMap::new();
    sources.insert("a.rs".to_string(), without_test_items(source));
    let found = escapes(&sources)?;
    let expected: BTreeMap<(String, String), usize> = [
        (("a.rs".to_string(), "after a test module".to_string()), 1),
        (("a.rs".to_string(), "under a doc comment".to_string()), 1),
        (("a.rs".to_string(), "not a literal".to_string()), 1),
        (("a.rs".to_string(), "after a test arm".to_string()), 1),
        (("a.rs".to_string(), "after a test arm with a block".to_string()), 1),
    ]
    .into_iter()
    .collect();
    assert_eq!(found, expected);
    Ok(())
}

/// A production module named `tests.rs` (included via unconditional `mod tests;`) is still scanned,
/// while an external module declared exclusively under `#[cfg(test)]` is excluded.
#[test]
fn the_escape_scan_includes_unconditional_tests_rs_and_excludes_cfg_test_modules() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("demo").join("src");
    fs::create_dir_all(&src)?;
    fs::write(src.join("lib.rs"), "mod tests;\n#[cfg(test)]\nmod only_tests;\n")?;
    fs::write(
        src.join("tests.rs"),
        "pub fn prod() { let _ = Claim::unclaimed(\"in prod tests.rs\"); }\n",
    )?;
    fs::write(
        src.join("only_tests.rs"),
        "pub fn test_only() { let _ = Claim::unclaimed(\"in cfg test mod\"); }\n",
    )?;
    let scanned = sources_under(dir.path())?;
    let found = escapes(&scanned)?;
    let expected: BTreeMap<(String, String), usize> =
        [(("demo/src/tests.rs".to_string(), "in prod tests.rs".to_string()), 1)]
            .into_iter()
            .collect();
    assert_eq!(found, expected);
    Ok(())
}

/// Inline modules (`mod storage { #[cfg(test)] mod fixtures; mod tests; }`) resolve nested
/// external module declarations against their child directory so nested `#[cfg(test)]` modules are
/// excluded while unconditional nested `mod tests;` stays scanned as production.
#[test]
fn the_escape_scan_recurses_into_inline_modules_for_cfg_test_declarations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("demo").join("src");
    fs::create_dir_all(src.join("storage"))?;
    fs::create_dir_all(src.join("test_inline"))?;
    fs::write(
        src.join("lib.rs"),
        "pub mod storage {\n    #[cfg(test)]\n    mod fixtures;\n    mod tests;\n}\n\
         #[cfg(test)]\nmod test_inline {\n    mod helper;\n}\n",
    )?;
    fs::write(
        src.join("storage").join("fixtures.rs"),
        "pub fn f() { let _ = Claim::unclaimed(\"in nested cfg test\"); }\n",
    )?;
    fs::write(
        src.join("storage").join("tests.rs"),
        "pub fn prod() { let _ = Claim::unclaimed(\"in nested prod tests\"); }\n",
    )?;
    fs::write(
        src.join("test_inline").join("helper.rs"),
        "pub fn h() { let _ = Claim::unclaimed(\"inside cfg test inline mod\"); }\n",
    )?;
    let scanned = sources_under(dir.path())?;
    let found = escapes(&scanned)?;
    let expected: BTreeMap<(String, String), usize> = [(
        (
            "demo/src/storage/tests.rs".to_string(),
            "in nested prod tests".to_string(),
        ),
        1,
    )]
    .into_iter()
    .collect();
    assert_eq!(found, expected);
    Ok(())
}

/// Inline modules carrying either an outer `#[cfg(test)]` or an inner `#![cfg(test)]` mark their
/// external child modules test-only, while an unconditional child stays scanned as production.
#[test]
fn the_escape_scan_handles_inner_and_outer_cfg_test_inline_modules() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("demo").join("src");
    fs::create_dir_all(src.join("outer_test"))?;
    fs::create_dir_all(src.join("inner_test"))?;
    fs::create_dir_all(src.join("prod_inline"))?;
    fs::write(
        src.join("lib.rs"),
        "#[cfg(test)]\nmod outer_test {\n    mod helper;\n}\n\
         mod inner_test {\n    #![cfg(test)]\n    mod helpers;\n}\n\
         mod prod_inline {\n    mod child;\n}\n",
    )?;
    fs::write(
        src.join("outer_test").join("helper.rs"),
        "pub fn h() { let _ = Claim::unclaimed(\"in outer cfg test\"); }\n",
    )?;
    fs::write(
        src.join("inner_test").join("helpers.rs"),
        "pub fn h() { let _ = Claim::unclaimed(\"in inner cfg test\"); }\n",
    )?;
    fs::write(
        src.join("prod_inline").join("child.rs"),
        "pub fn p() { let _ = Claim::unclaimed(\"in prod child\"); }\n",
    )?;
    let scanned = sources_under(dir.path())?;
    let found = escapes(&scanned)?;
    let expected: BTreeMap<(String, String), usize> = [(
        ("demo/src/prod_inline/child.rs".to_string(), "in prod child".to_string()),
        1,
    )]
    .into_iter()
    .collect();
    assert_eq!(found, expected);
    Ok(())
}

/// No source builds an identifier out of view (`paste!`, `concat_idents!`): the escape scan reads the
/// word `unclaimed`, and a macro that pastes it together would hide a write without a claim.
#[test]
fn no_source_pastes_identifiers_together() -> Result<()> {
    let pasting = Regex::new(r"\b(?:paste|concat_idents)\s*!|\bpaste::")?;
    let found: Vec<String> = sources()?
        .iter()
        .flat_map(|(file, source)| {
            pasting
                .find_iter(source)
                .map(move |hit| format!("{file}: {}", hit.as_str()))
        })
        .collect();
    assert!(found.is_empty(), "{found:#?}");
    assert_eq!(SOURCE_DIRS, ["src", "examples"]);
    Ok(())
}

/// The writers without a claim (`put_bytes`, `put_reader`, `put_async`, `put_file`, `rekey`) live in
/// `ownhealth_core::testing`, for tests: no other source calls one, so production code writes only
/// through a claim it names.
#[test]
fn only_tests_call_the_writers_without_a_claim() -> Result<()> {
    let call = Regex::new(r"\.(?:put_bytes|put_reader|put_async|put_file|rekey)\s*\(")?;
    let found: Vec<String> = sources()?
        .iter()
        .filter(|(file, _)| file.as_str() != "ownhealth-core/src/testing.rs")
        .flat_map(|(file, source)| {
            call.find_iter(source)
                .map(move |hit| format!("{file}: {}", hit.as_str()))
        })
        .collect();
    assert!(found.is_empty(), "call the claimed writer instead: {found:#?}");
    Ok(())
}

#[test]
fn only_blobs_unlinks_a_file_of_the_store() -> Result<()> {
    let sources = sources()?;
    let raw = Regex::new(r"\.(?:unlink|unlink_owned|remove_plain|remove_sealed)\s*\(")?;
    let retire = Regex::new(r"\.retire_plain\s*\(")?;
    let mut found = Vec::new();
    for (file, source) in &sources {
        if file == BLOBS {
            continue;
        }
        for hit in raw.find_iter(source) {
            found.push(format!("{file}: {}", hit.as_str()));
        }
        if file != RETIRES_PLAIN {
            for hit in retire.find_iter(source) {
                found.push(format!("{file}: {}", hit.as_str()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "a file of the store goes only through blobs::unlink_unheld (or the seal job's retire_plain): {found:#?}"
    );
    // The raw unlinks are private to `blobs`, so no other crate can call them.
    let public =
        Regex::new(r"\bpub(?:\([a-z]+\))?\s+(?:async\s+)?fn\s+(unlink|unlink_owned|remove_plain|remove_sealed)\b")?;
    let blobs = &sources[BLOBS];
    let public: Vec<_> = public.captures_iter(blobs).map(|c| c[1].to_string()).collect();
    assert!(public.is_empty(), "a raw unlink of the store is public: {public:?}");
    assert!(
        blobs.contains("pub async fn unlink_unheld("),
        "blobs::unlink_unheld is the way a file goes"
    );
    Ok(())
}

#[test]
fn every_job_kind_says_whether_its_payload_names_a_file() {
    ownhealth::register_lanes();
    let registered: BTreeSet<String> = registered_kinds().into_iter().collect();
    let with: BTreeSet<String> = JOB_BLOBS.iter().map(|(kind, _)| (*kind).to_string()).collect();
    let without: BTreeSet<String> = JOBS_WITHOUT_BLOBS.iter().map(|(kind, _)| (*kind).to_string()).collect();
    assert!(
        with.is_disjoint(&without),
        "a kind is in both lists: {:?}",
        with.intersection(&without)
    );
    let listed: BTreeSet<String> = with.union(&without).cloned().collect();
    assert_eq!(
        registered, listed,
        "a job kind is not in blobs::JOB_BLOBS (with the payload shapes that name its files) or in \
         blobs::JOBS_WITHOUT_BLOBS (with the reason it names none)"
    );
}

/// A payload of `kind` that names `sha` the way `shape` does.
fn payload(profile: uuid::Uuid, shape: &JobBlob, sha: &str) -> Value {
    let mut payload = json!({"profile_id": profile.to_string(), "household_id": uuid::Uuid::nil().to_string()});
    match shape {
        JobBlob::Field(key) => payload[*key] = json!(sha),
        JobBlob::ObjectValues(key) => payload[*key] = json!({"Alex Rivera.vcf.gz.tbi": sha}),
    }
    payload
}

#[tokio::test]
async fn the_holders_query_sees_a_live_job_of_every_kind_that_names_a_file() -> Result<()> {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let family = create_rivera_family(&mut conn, "Rivera").await?;
    let (alex, sam) = (family.profile("alex"), family.profile("sam"));
    let mut seen = 0;
    for (n, (kind, shapes)) in JOB_BLOBS.iter().enumerate() {
        assert!(
            !shapes.is_empty(),
            "{kind} is listed with no shape its payload names a file in"
        );
        for (m, shape) in shapes.iter().enumerate() {
            // A file of its own for each case, upper case as a payload may write it.
            let sha = format!("{:02x}{:02x}", n, m).repeat(16).to_ascii_uppercase();
            let before = holders(&mut conn, Some(alex), &sha).await?;
            assert!(!before.any, "{kind} {shape:?}: held before its job");
            let key = format!("{kind}:{n}:{m}");
            let id = enqueue(
                &mut conn,
                kind,
                &payload(alex, shape, &sha),
                EnqueueOptions::dedupe(&key),
            )
            .await?
            .expect("a new job");
            let held = holders(&mut conn, Some(alex), &sha).await?;
            assert!(
                held.mine && held.any,
                "{kind} {shape:?}: a queued job's file is not held: {held:?}"
            );
            let other = holders(&mut conn, Some(sam), &sha).await?;
            assert!(!other.mine && other.any, "{kind} {shape:?}: {other:?}");
            assert!(holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}");
            sqlx::query("update job set state = 'running' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(
                holders(&mut conn, Some(alex), &sha).await?.mine,
                "{kind} {shape:?}: running"
            );
            // A job whose upload was released holds nothing, nor does a finished one.
            sqlx::query("update job set payload = payload || '{\"upload_released\": true}' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(!holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}: released");
            sqlx::query("update job set state = 'done', payload = payload - 'upload_released' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(!holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}: done");
            seen += 1;
        }
    }
    assert!(seen >= JOB_BLOBS.len(), "every kind has a shape");
    Ok(())
}
