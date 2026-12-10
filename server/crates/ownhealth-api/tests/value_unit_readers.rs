//! A row's value unit has one reader: `ownhealth_normalize::value_ucum`. It reads the UCUM code
//! the row's own part of a received resource sent (the part its `import_ref` names), and the unit a
//! reviewer corrected it to. Readers that read the code sent by themselves judged a panel row on
//! another component's unit, or on the code a reviewer had corrected; this scan refuses a new one.

use std::path::Path;

use proc_macro2::{Delimiter, TokenStream, TokenTree};

/// The readers that came before `value_ucum`: none may be called again.
const RETIRED: [&str; 4] = ["received_ucum", "source_ucum", "stored_source_ucum", "stored_unit_code"];

/// The code a part sent, read only inside `value_ucum`.
const SENT: &str = "sent_ucum";
/// Where it is defined, and where `value_ucum` calls it once.
const SENT_HOME: &str = "ownhealth-core/src/fhir.rs";
const SENT_READER: &str = "ownhealth-normalize/src/store.rs";

fn rust_files(dir: &Path, check: &mut impl FnMut(&Path)) {
    for entry in dir.read_dir().expect("read source directory") {
        let entry = entry.expect("source directory entry");
        let path = entry.path();
        if entry.file_type().expect("source file type").is_dir() {
            rust_files(&path, check);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            check(&path);
        }
    }
}

/// An identifier, the token after it, and the identifier its path names next (`a::b`: `b`).
struct Ident {
    name: String,
    next: Option<TokenTree>,
    path_next: Option<String>,
}

/// Every identifier in `stream`, nested groups included. Comments and doc comments are not
/// identifiers, so they never count.
fn idents(stream: TokenStream, out: &mut Vec<Ident>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Ident(id) => {
                let colon = |j: usize| matches!(tokens.get(j), Some(TokenTree::Punct(p)) if p.as_char() == ':');
                let path_next = match tokens.get(i + 3) {
                    Some(TokenTree::Ident(n)) if colon(i + 1) && colon(i + 2) => Some(n.to_string()),
                    _ => None,
                };
                out.push(Ident {
                    name: id.to_string(),
                    next: tokens.get(i + 1).cloned(),
                    path_next,
                });
            }
            TokenTree::Group(g) => idents(g.stream(), out),
            _ => {}
        }
    }
}

fn is_call(next: Option<&TokenTree>) -> bool {
    matches!(next, Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
}

/// What one file breaks: a retired reader called, `sent_ucum` named outside its two places, a
/// `ValuePart` built outside core instead of read from the row's `import_ref`. With the count of
/// `sent_ucum` calls.
fn breaks(relative: &str, source: &str) -> (Vec<String>, usize) {
    let mut found = Vec::new();
    idents(source.parse().expect("tokenize Rust source"), &mut found);
    let mut broken = Vec::new();
    let mut sent_calls = 0;
    let in_core = relative.starts_with("ownhealth-core/src/");
    for Ident { name, next, path_next } in &found {
        if RETIRED.contains(&name.as_str()) && is_call(next.as_ref()) {
            broken.push(format!("{relative}: calls {name}, read the unit with value_ucum"));
        }
        if name == SENT {
            if relative != SENT_HOME && relative != SENT_READER {
                broken.push(format!("{relative}: names {SENT}, read the unit with value_ucum"));
            }
            if is_call(next.as_ref()) {
                sent_calls += 1;
            }
        }
        // `ValuePart::<variant>` or `ValuePart::default()`: a part not read from the row
        if name == "ValuePart"
            && !in_core
            && let Some(built) = path_next
            && ["Unknown", "Resource", "Component", "default"].contains(&built.as_str())
        {
            broken.push(format!(
                "{relative}: builds ValuePart::{built}, read the row's part with ValuePart::of_import_ref"
            ));
        }
    }
    (broken, sent_calls)
}

#[test]
fn every_reader_of_a_value_unit_goes_through_value_ucum() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("server crates");
    let mut broken = Vec::new();
    let mut reader_calls = None;
    for krate in crates.read_dir().expect("server crates") {
        let src = krate.expect("crate path").path().join("src");
        if !src.is_dir() {
            continue;
        }
        rust_files(&src, &mut |path| {
            let relative = path
                .strip_prefix(crates)
                .expect("crate source path")
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(path).expect("read Rust source");
            let (b, calls) = breaks(&relative, &source);
            broken.extend(b);
            if relative == SENT_READER {
                reader_calls = Some(calls);
            }
        });
    }
    assert!(broken.is_empty(), "{broken:#?}");
    assert_eq!(
        reader_calls,
        Some(1),
        "value_ucum is the one caller of {SENT} in {SENT_READER}"
    );
}

#[test]
fn a_retired_reader_is_caught_through_a_path() {
    let (broken, _) = breaks(
        "ownhealth-api/src/routes/x.rs",
        "fn f() { let u = normalize::source_ucum(true, Some(&r), None); }",
    );
    assert_eq!(broken.len(), 1, "{broken:?}");
}

#[test]
fn the_code_sent_read_outside_value_ucum_is_caught() {
    let (broken, calls) = breaks(
        "ownhealth-rules/src/engine.rs",
        "use ownhealth_core::fhir::sent_ucum as code; fn f() { ownhealth_core::fhir::sent_ucum(&r, p, None); }",
    );
    assert_eq!((broken.len(), calls), (2, 1), "{broken:?}");
}

#[test]
fn a_part_not_read_from_the_row_is_caught() {
    for built in ["ValuePart::Unknown", "ValuePart::Component(1)", "ValuePart::default()"] {
        let (broken, _) = breaks(
            "ownhealth-api/src/routes/x.rs",
            &format!("fn f() {{ let p = {built}; }}"),
        );
        assert_eq!(broken.len(), 1, "{built}: {broken:?}");
    }
    let (broken, _) = breaks(
        "ownhealth-api/src/routes/x.rs",
        "fn f() { let p = ValuePart::of_import_ref(r.as_deref()); }",
    );
    assert!(broken.is_empty(), "{broken:?}");
}

#[test]
fn comments_and_docs_naming_a_reader_are_not_calls() {
    let (broken, calls) = breaks(
        "ownhealth-normalize/src/store.rs",
        "/// once received_ucum(x) and source_ucum(y)\n// stored_unit_code(z)\nfn f() {}",
    );
    assert_eq!((broken.len(), calls), (0, 0), "{broken:?}");
}
