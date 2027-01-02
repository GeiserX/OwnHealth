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
/// Where low-level unit parsing lives; callers outside use `units::read_unit` or `units::unit_of`.
const UNITS_HOME: &str = "ownhealth-normalize/src/units.rs";
/// Public `to_ucum` facade home: only the single `fn to_ucum` definition is allowed here.
const TO_UCUM_FACADE_HOME: &str = "ownhealth-normalize/src/lib.rs";
/// Display-only `to_ucum` callers outside `units.rs`:
/// - `ownhealth-ingest-pdf/src/tables.rs`: PDF table-column layout classifier for printed tokens.
const TO_UCUM_ALLOWLIST: [&str; 1] = ["ownhealth-ingest-pdf/src/tables.rs"];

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

/// An identifier, the identifier before it, the token after it, and the identifier its path names next (`a::b`: `b`).
struct Ident {
    prev: Option<String>,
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
                let prev = match i.checked_sub(1).and_then(|j| tokens.get(j)) {
                    Some(TokenTree::Ident(p)) => Some(p.to_string()),
                    _ => None,
                };
                let colon = |j: usize| matches!(tokens.get(j), Some(TokenTree::Punct(p)) if p.as_char() == ':');
                let path_next = match tokens.get(i + 3) {
                    Some(TokenTree::Ident(n)) if colon(i + 1) && colon(i + 2) => Some(n.to_string()),
                    _ => None,
                };
                out.push(Ident {
                    prev,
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

/// True when a call's argument list is `(x, x)` with the exact same two arguments (such as
/// `unit_of(unit, unit)`, which guesses both UCUM and display from one string instead of naming
/// the string's origin via `read_unit`).
fn has_duplicate_two_args(next: Option<&TokenTree>) -> bool {
    let Some(TokenTree::Group(g)) = next else {
        return false;
    };
    if g.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let mut parts: Vec<String> = vec![String::new()];
    for token in g.stream() {
        match &token {
            TokenTree::Punct(p) if p.as_char() == ',' => parts.push(String::new()),
            _ => {
                if let Some(last) = parts.last_mut() {
                    last.push_str(&token.to_string());
                }
            }
        }
    }
    if parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    parts.len() == 2 && !parts[0].is_empty() && parts[0] == parts[1]
}

/// What one file breaks: a retired reader called, `sent_ucum` named outside its two places, a
/// `ValuePart` built outside core instead of read from the row's `import_ref`, or a low-level
/// `to_ucum` / `parse_ucum` / `unit_of(x, x)` call outside `units.rs`. With the count of
/// `sent_ucum` calls.
fn breaks(relative: &str, source: &str) -> (Vec<String>, usize) {
    let mut found = Vec::new();
    idents(source.parse().expect("tokenize Rust source"), &mut found);
    let mut broken = Vec::new();
    let mut sent_calls = 0;
    let in_core = relative.starts_with("ownhealth-core/src/");
    let in_units = relative == UNITS_HOME;
    let mut facade_to_ucum_defs = 0usize;
    for Ident {
        prev,
        name,
        next,
        path_next,
    } in &found
    {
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
        if !in_units {
            if name == "to_ucum" {
                let is_facade_def =
                    relative == TO_UCUM_FACADE_HOME && prev.as_deref() == Some("fn") && facade_to_ucum_defs == 0;
                if is_facade_def {
                    facade_to_ucum_defs += 1;
                } else if !TO_UCUM_ALLOWLIST.contains(&relative) {
                    broken.push(format!(
                        "{relative}: names to_ucum directly, route through units::read_unit(raw, UnitOrigin::...) or UnitInput"
                    ));
                }
            }
            if name == "parse_ucum" {
                broken.push(format!(
                    "{relative}: names parse_ucum directly, route through units::read_unit(raw, UnitOrigin::UcumCode)"
                ));
            }
            if is_call(next.as_ref()) && name == "unit_of" && has_duplicate_two_args(next.as_ref()) {
                broken.push(format!(
                    "{relative}: calls unit_of(x, x) with duplicate arguments, pass an explicit UnitOrigin to units::read_unit"
                ));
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

#[test]
fn guessing_unit_readers_outside_units_are_caught() {
    let (broken, _) = breaks(
        "ownhealth-normalize/src/store.rs",
        "fn f(u: Option<&str>) { let _ = to_ucum(u); let _ = parse_ucum(\"mg/dL\"); let _ = unit_of(u, u); }",
    );
    assert_eq!(broken.len(), 3, "{broken:?}");
    let (fn_ptr, _) = breaks(
        "ownhealth-api/src/routes/archive.rs",
        "fn f(u: Option<&str>) { let _ = u.and_then(ownhealth_normalize::to_ucum); }",
    );
    assert_eq!(fn_ptr.len(), 1, "{fn_ptr:?}");
    let (lib_extra, _) = breaks(
        "ownhealth-normalize/src/lib.rs",
        "pub fn to_ucum(s: &str) -> Option<String> { None } fn g(u: Option<&str>) { let _ = u.and_then(to_ucum); }",
    );
    assert_eq!(lib_extra.len(), 1, "{lib_extra:?}");
    let (ok, _) = breaks(
        "ownhealth-normalize/src/store.rs",
        "fn f(c: Option<&str>, d: Option<&str>) { let _ = unit_of(c, d); }",
    );
    assert!(ok.is_empty(), "{ok:?}");
}

/// Judge and derive files where `"unit_ucum"` string literals and struct destructuring patterns
/// (`let Observation { unit_ucum, .. } = ...`) are also forbidden outside explicit allowlist sites.
fn is_judge_or_derive_file(relative: &str) -> bool {
    relative.starts_with("ownhealth-normalize/src/")
        || relative == "ownhealth-core/src/observations.rs"
        || relative == "ownhealth-ingest-structured/src/manual.rs"
}

/// Explicit allowlist of `(relative_path, fn_name, receiver_ident)` for `.unit_ucum` reads across
/// every crate's `src/`: storage writes, derive output plumbing, rederive diffing, duplicate
/// comparison, display/chart unit conversion, and FHIR export rendering. `fn_name == "*"` matches
/// any function in that file.
const UNIT_UCUM_READ_ALLOWLIST: &[(&str, &str, &str)] = &[
    // `ResolveQuery.unit_ucum`: already resolved through `UnitInput`, never an observation column.
    ("ownhealth-normalize/src/resolve.rs", "*", "q"),
    // `DerivedIdentity` output plumbing and `DeriveIn.unit_ucum` (#377) in `ownhealth-normalize/src/lib.rs`.
    ("ownhealth-normalize/src/lib.rs", "from_derived", "derived"),
    ("ownhealth-normalize/src/lib.rs", "from_observation", "obs"),
    ("ownhealth-normalize/src/lib.rs", "apply_derived_identity", "prev"),
    ("ownhealth-normalize/src/lib.rs", "apply_derived_identity", "identity"),
    ("ownhealth-normalize/src/lib.rs", "derive_measurement", "x"),
    // Storage writes, duplicate comparison, and rederive diffing in `ownhealth-normalize/src/store.rs`.
    // Note: `judge` is NOT allowlisted by receiver name (`d`); only `obs.unit_ucum = d.unit_ucum`
    // is permitted so `let d = &obs; d.unit_ucum` is caught.
    ("ownhealth-normalize/src/store.rs", "normalize_with_previous", "derived"),
    // `accepted_matches` holds the comparison `duplicates` made, unchanged (#550): whether two values
    // are on one scale, which decides a duplicate or conflict check and never a stored value.
    ("ownhealth-normalize/src/store.rs", "accepted_matches", "derived"),
    ("ownhealth-normalize/src/store.rs", "accepted_matches", "r"),
    ("ownhealth-normalize/src/store.rs", "diff", "o"),
    ("ownhealth-normalize/src/store.rs", "diff", "d"),
    // Keeps the stored unit of a result that is left to a person, and compares it with itself, so that an older
    // spelling is no change. No value is converted or judged on it.
    ("ownhealth-normalize/src/store.rs", "diff_with_stored_unit", "stored"),
    // Answers only whether a queued card counts cells per field, which names its test. It gives the unit to nobody.
    ("ownhealth-normalize/src/store.rs", "counted_per_field", "card"),
    ("ownhealth-normalize/src/store.rs", "derived_layer", "derived"),
    ("ownhealth-normalize/src/store.rs", "rederive_results", "derived"),
    // Struct conversion, edit payload, and SQL storage write in `ownhealth-core/src/observations.rs`.
    ("ownhealth-core/src/observations.rs", "correction_input", "self"),
    // Clears a placeholder code and returns nothing, so no caller learns the code from it (#593).
    ("ownhealth-core/src/observations.rs", "drop_placeholder_code", "self"),
    ("ownhealth-core/src/observations.rs", "apply_with_archive", "self"),
    ("ownhealth-core/src/observations.rs", "commit_observation", "obs"),
    // Compares two stored versions as they are: whether a later one still says what the reader saw (#651). It judges
    // no value on this code, and another spelling of the same unit counts as a difference.
    ("ownhealth-core/src/observations.rs", "read_fields", "observation"),
    // FHIR export rendering in `ownhealth-core/src/fhir.rs`.
    ("ownhealth-core/src/fhir.rs", "of_new", "o"),
    ("ownhealth-core/src/fhir.rs", "of_stored", "o"),
    ("ownhealth-core/src/fhir.rs", "reference_range", "self"),
    ("ownhealth-core/src/fhir.rs", "quantity_unit", "self"),
    ("ownhealth-core/src/fhir.rs", "try_apply", "self"),
    // Archive evidence mapping in `ownhealth-core/src/archive.rs`.
    ("ownhealth-core/src/archive.rs", "reading", "self"),
    ("ownhealth-core/src/archive.rs", "from_pdf", "obs"),
    // Dedup comparison and SQL bind in `ownhealth-core/src/dedup.rs`.
    ("ownhealth-core/src/dedup.rs", "match_observations", "obs"),
    ("ownhealth-core/src/dedup.rs", "same_manual_observations", "obs"),
    // PDF import dedup comparison in `ownhealth-ingest-pdf/src/import.rs`.
    ("ownhealth-ingest-pdf/src/import.rs", "same_value", "old"),
    ("ownhealth-ingest-pdf/src/import.rs", "same_value", "new"),
    // FHIR import mapping in `ownhealth-ingest-structured`.
    ("ownhealth-ingest-structured/src/fhir/mapping.rs", "obs_row", "val"),
    // Display/chart unit conversion in `ownhealth-api/src/routes/observations.rs`.
    ("ownhealth-api/src/routes/observations.rs", "shown", "r"),
    ("ownhealth-api/src/routes/observations.rs", "of", "r"),
    ("ownhealth-api/src/routes/observations.rs", "trend", "r"),
    // MCP display serialization.
    ("ownhealth-mcp/src/tools/propose.rs", "read_as", "o"),
    ("ownhealth-mcp/src/tools/observations.rs", "obs_row", "r"),
    // Rules glance display conversion.
    ("ownhealth-rules/src/glance.rs", "band", "p"),
];

fn is_cfg_test_attr(tokens: &[TokenTree], i: usize) -> bool {
    matches!(tokens.get(i), Some(TokenTree::Punct(p)) if p.as_char() == '#')
        && matches!(tokens.get(i + 1), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket && g.stream().to_string().replace(' ', "") == "cfg(test)")
}

fn is_destructuring_unit_ucum(stream: TokenStream) -> bool {
    let inner: Vec<TokenTree> = stream.into_iter().collect();
    for (idx, tt) in inner.iter().enumerate() {
        if let TokenTree::Ident(id) = tt
            && id == "unit_ucum"
        {
            let prev_is_dot = idx
                .checked_sub(1)
                .is_some_and(|j| matches!(&inner[j], TokenTree::Punct(p) if p.as_char() == '.'));
            if !prev_is_dot {
                return true;
            }
        }
    }
    false
}

fn scan_unit_ucum_reads(
    relative: &str,
    stream: TokenStream,
    current_fn: Option<&str>,
    in_changed_call: bool,
    in_pat_group: bool,
    out: &mut Vec<String>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut active_fn: Option<String> = current_fn.map(str::to_string);
    let mut skip_next_mod = false;
    let judge_or_derive = is_judge_or_derive_file(relative);
    let mut i = 0;
    while i < tokens.len() {
        if is_cfg_test_attr(&tokens, i) {
            skip_next_mod = true;
            i += 2;
            continue;
        }
        match &tokens[i] {
            TokenTree::Ident(id) if id == "mod" && skip_next_mod => {
                skip_next_mod = false;
                // Skip `mod tests { ... }`
                i += 1;
                while i < tokens.len() {
                    if matches!(&tokens[i], TokenTree::Group(g) if g.delimiter() == Delimiter::Brace) {
                        i += 1;
                        break;
                    }
                    if matches!(&tokens[i], TokenTree::Punct(p) if p.as_char() == ';') {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            TokenTree::Ident(id) if id == "fn" => {
                skip_next_mod = false;
                if let Some(TokenTree::Ident(name)) = tokens.get(i + 1) {
                    active_fn = Some(name.to_string());
                }
            }
            TokenTree::Ident(id) if id == "changed" => {
                if let Some(TokenTree::Group(g)) = tokens.get(i + 1)
                    && g.delimiter() == Delimiter::Parenthesis
                {
                    scan_unit_ucum_reads(relative, g.stream(), active_fn.as_deref(), true, false, out);
                    i += 2;
                    continue;
                }
            }
            TokenTree::Literal(lit) if judge_or_derive && lit.to_string() == "\"unit_ucum\"" => {
                let fn_name = active_fn.as_deref().unwrap_or("<top>");
                let allowed_lit = (relative == "ownhealth-normalize/src/store.rs" && fn_name == "diff")
                    || (relative == "ownhealth-core/src/observations.rs" && fn_name == "apply_with_archive");
                if !allowed_lit {
                    out.push(format!(
                        "{relative} ({fn_name}): string literal \"unit_ucum\" is disallowed in judge/derive files"
                    ));
                }
            }
            TokenTree::Punct(p) if p.as_char() == '.' => {
                if let Some(TokenTree::Ident(field)) = tokens.get(i + 1)
                    && field == "unit_ucum"
                {
                    let is_assign = matches!(
                        tokens.get(i + 2),
                        Some(TokenTree::Punct(eq)) if eq.as_char() == '=' && eq.spacing() == proc_macro2::Spacing::Alone
                    );
                    if !is_assign {
                        let recv = match i.checked_sub(1).and_then(|j| tokens.get(j)) {
                            Some(TokenTree::Ident(r)) => r.to_string(),
                            _ => "<expr>".to_string(),
                        };
                        let fn_name = active_fn.as_deref().unwrap_or("<top>");
                        // In `apply_with_archive`, allow ONLY `&obs.unit_ucum` inside `changed(...)`.
                        let preceded_by_amp = i
                            .checked_sub(2)
                            .is_some_and(|j| matches!(&tokens[j], TokenTree::Punct(a) if a.as_char() == '&'));
                        let is_changed_cmp = relative == "ownhealth-core/src/observations.rs"
                            && fn_name == "apply_with_archive"
                            && in_changed_call
                            && preceded_by_amp
                            && recv == "obs"
                            && !matches!(tokens.get(i + 2), Some(TokenTree::Punct(dot)) if dot.as_char() == '.');
                        // In `store.rs::judge`, allow ONLY `obs.unit_ucum = d.unit_ucum;` so an
                        // alias like `let d = &obs; d.unit_ucum` is caught.
                        let is_judge_derived_write = relative == "ownhealth-normalize/src/store.rs"
                            && fn_name == "judge"
                            && recv == "d"
                            && i >= 5
                            && matches!(&tokens[i - 5], TokenTree::Ident(o) if o == "obs")
                            && matches!(&tokens[i - 4], TokenTree::Punct(dot) if dot.as_char() == '.')
                            && matches!(&tokens[i - 3], TokenTree::Ident(u) if u == "unit_ucum")
                            && matches!(&tokens[i - 2], TokenTree::Punct(eq) if eq.as_char() == '=' && eq.spacing() == proc_macro2::Spacing::Alone);
                        let allowed = is_changed_cmp
                            || is_judge_derived_write
                            || UNIT_UCUM_READ_ALLOWLIST
                                .iter()
                                .any(|(f, func, r)| *f == relative && (*func == "*" || *func == fn_name) && *r == recv);
                        if !allowed {
                            out.push(format!(
                                "{relative} ({fn_name}): reads `{recv}.unit_ucum`, use `explicit_ucum` / `basis.carried_ucum` instead"
                            ));
                        }
                    }
                }
            }
            TokenTree::Group(g) => {
                let next_starts_pat = match tokens.get(i + 1) {
                    Some(TokenTree::Punct(p)) if matches!(p.as_char(), '=' | '|') => true,
                    Some(TokenTree::Punct(p)) if in_pat_group && p.as_char() == ',' => true,
                    Some(TokenTree::Ident(id)) if id == "if" => true,
                    None => in_pat_group,
                    _ => false,
                };
                if judge_or_derive && g.delimiter() == Delimiter::Brace {
                    // Flag struct destructuring patterns like `let Observation { unit_ucum, .. } = ...`,
                    // `Observation { unit_ucum, .. } => ...`, or nested `Some(Obs { unit_ucum, .. }) => ...`
                    // in judge/derive files.
                    if next_starts_pat && is_destructuring_unit_ucum(g.stream()) {
                        let fn_name = active_fn.as_deref().unwrap_or("<top>");
                        out.push(format!(
                            "{relative} ({fn_name}): destructures `unit_ucum` in judge/derive file"
                        ));
                    }
                }
                let child_in_pat =
                    matches!(g.delimiter(), Delimiter::Parenthesis | Delimiter::Bracket) && next_starts_pat;
                scan_unit_ucum_reads(
                    relative,
                    g.stream(),
                    active_fn.as_deref(),
                    in_changed_call,
                    child_in_pat,
                    out,
                );
            }
            _ => {}
        }
        i += 1;
    }
}

fn unit_ucum_breaks(relative: &str, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    scan_unit_ucum_reads(
        relative,
        source.parse().expect("tokenize Rust source"),
        None,
        false,
        false,
        &mut out,
    );
    out
}

#[test]
fn derived_unit_ucum_is_only_read_on_allowlist() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("server crates");
    let mut broken = Vec::new();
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
            broken.extend(unit_ucum_breaks(&relative, &source));
        });
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
fn derived_unit_ucum_guard_catches_disallowed_reads() {
    let b1 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn stored_value_ucum(row: &Obs) { let _ = row.unit_ucum.as_deref(); }",
    );
    assert_eq!(b1.len(), 1, "{b1:?}");
    let b2 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn judge(obs: &Obs) { let _ = obs.unit_ucum.as_deref(); }",
    );
    assert_eq!(b2.len(), 1, "{b2:?}");
    let b3 = unit_ucum_breaks(
        "ownhealth-core/src/observations.rs",
        "fn apply_with_archive(obs: &Obs) { let _ = obs.unit_ucum.clone(); }",
    );
    assert_eq!(b3.len(), 1, "{b3:?}");
    let b4 = unit_ucum_breaks(
        "ownhealth-ingest-structured/src/manual.rs",
        "fn prepare(prev: &Obs) { let _ = prev.unit_ucum.as_deref(); }",
    );
    assert_eq!(b4.len(), 1, "{b4:?}");
    // the functions around `diff_with_stored_unit` and `counted_per_field` may not read the unit themselves
    for source in [
        "fn rederive_results(r: &Obs) { let _ = r.unit_ucum.as_deref(); }",
        "fn rederive_results(changed: &mut Map) { changed.shift_remove(\"unit_ucum\"); }",
        "fn refresh_archive_rows(obs: &Obs) { let _ = obs.unit_ucum.as_deref(); }",
    ] {
        let b = unit_ucum_breaks("ownhealth-normalize/src/store.rs", source);
        assert_eq!(b.len(), 1, "{source}: {b:?}");
    }
}

#[test]
fn derived_unit_ucum_guard_catches_apply_archive_bypass() {
    let b = unit_ucum_breaks(
        "ownhealth-core/src/observations.rs",
        "fn apply_with_archive(obs: Obs, mut edited: Edited) { edited.previous_unit_ucum = obs.unit_ucum; }",
    );
    assert_eq!(
        b.len(),
        1,
        "must catch `edited.previous_unit_ucum = obs.unit_ucum;`: {b:?}"
    );
    let ok = unit_ucum_breaks(
        "ownhealth-core/src/observations.rs",
        "fn apply_with_archive(self_u: &Option<String>, obs: &Obs) { let _ = changed(self_u, &obs.unit_ucum); }",
    );
    assert!(ok.is_empty(), "{ok:?}");
}

#[test]
fn derived_unit_ucum_guard_catches_judge_alias_and_patterns() {
    let b1 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn judge(obs: &Obs) { let d = &obs; let _ = d.unit_ucum; }",
    );
    assert_eq!(b1.len(), 1, "must catch `let d = &obs; d.unit_ucum` in judge: {b1:?}");
    let b2 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn judge(row: &serde_json::Value) { let _ = row.get(\"unit_ucum\"); }",
    );
    assert_eq!(b2.len(), 1, "must catch string literal \"unit_ucum\" in judge: {b2:?}");
    let b3 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn judge(obs: Obs) { let Obs { unit_ucum, .. } = obs; let _ = unit_ucum; }",
    );
    assert_eq!(b3.len(), 1, "must catch destructuring `unit_ucum` in judge: {b3:?}");
    let b4 = unit_ucum_breaks(
        "ownhealth-normalize/src/store.rs",
        "fn judge(opt: Option<Obs>) { match opt { Some(Obs { unit_ucum, .. }) => { let _ = unit_ucum; } None => {} } }",
    );
    assert_eq!(
        b4.len(),
        1,
        "must catch nested match-arm destructuring `Some(Obs {{ unit_ucum, .. }})` in judge: {b4:?}"
    );
}

#[test]
fn derived_unit_ucum_guard_catches_routes_read() {
    let b = unit_ucum_breaks(
        "ownhealth-api/src/routes/archive.rs",
        "fn approve(obs: &Obs) { let _ = obs.unit_ucum.as_deref(); }",
    );
    assert_eq!(b.len(), 1, "must catch `.unit_ucum` read in routes: {b:?}");
}
