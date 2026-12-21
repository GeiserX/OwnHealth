//! Every reader of relatives outside the family module goes through `family::gate` (#305 review,
//! findings 1, 3, 4, 10, 17). A shared relative's sensitivity comes from its resolved inputs, and a
//! local relative's from its labels and its generic restriction, so a read that fills a relative
//! itself, or checks its labels alone, can show what it must not. This test reads the source of every
//! crate and every live view and function of `migrations/*.sql`, and fails on:
//!
//! - an ungated read of relatives outside `ownhealth-core/src/family.rs` and `ownhealth-core/src/family/`;
//! - a label check without the restriction, in any file that deals with relatives (the family module,
//!   or any file that names `family`, a `Member`, a `FamilyMemberHistory` or a held `"member"`):
//!   `sensitivity.is_empty()` or `.len()`, a raw resource's `sensitivity(r).is_empty()`, or a held
//!   payload's `get("sensitivity")` or `["sensitivity"]`. The rules are `Member::is_sensitive`
//!   (`MemberIn::is_sensitive` for a version not stored yet), `mapping::is_sensitive` for a FHIR
//!   resource as received, and the review list's `held_sensitive` for a held payload. A statement
//!   that names the restriction passes; one that only shows or validates labels says so with a
//!   `gate: labels` comment on the line before (#328 review round 4: the review list checked a held
//!   relative's labels alone);
//! - SQL that reads `family_member` and filters on a relative's labels, its `sensitivity` column under
//!   any name (`= '{}'`, `<> '{}'`, `cardinality(...)`, `array_length(...)`): the rule in SQL is
//!   `family_member_access.sensitive`, which joins the labels, the restriction and a shared relative's
//!   inputs (#305 review round 6);
//! - SQL that reads a held relative's labels (`'member'->'sensitivity'`) at all: the rule is
//!   `oh_held_is_sensitive`, which reads the payload it is given;
//! - SQL that names `family_member` and its labels but that PostgreSQL's parser cannot read: the scan
//!   cannot check it, so it fails until it is written whole.
//!
//! SQL is read by PostgreSQL's own parser (`pg_query`, libpg_query, #393): each query level binds its
//! CTEs, relations and aliases as PostgreSQL binds them, a string is a string, a name folds as
//! PostgreSQL folds it, and a label column keeps its labels through a CTE, a subquery, a projection or
//! a column list that renames it. A function body is read in its language: SQL as SQL, PL/pgSQL
//! statement by statement. A `format!` piece is read as a name no relation has.
//!
//! Rust is read as tokens (#328 review round 5), with the lexer the compiler's macros use
//! (`proc-macro2`): comments are gone, a `//` inside a string is a string, a check split over lines is
//! one check, a doc comment is not SQL, and only the items under `#[cfg(test)]` are skipped, wherever
//! they sit. A string literal is read as the program sees it, escapes and line continuations decoded.
//! A filter kept apart from its query (a `format!` fragment, a `const`, a helper's literal) counts with
//! every query of its file, and with the queries of any file that names the function or constant that
//! holds it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex::Regex;
use serde_json::Value;

/// Calls that read a relative or shared facts without the caller's grant, as path segments.
const UNGATED: &[&[&str]] = &[
    &["family", "get"],
    &["family", "get_at"],
    &["family", "list"],
    &["hydrate_with_current_sensitivity"],
    &["shared", "current"],
    &["shared", "resolved_at"],
    &["shared", "load"],
    &["shared", "hydrate"],
    &["relative_visible"],
];

const LABELS_OK: &str = "gate: labels";

/// Names that check the restriction, or the whole predicate.
const RESTRICTION: &[&str] = &["restricted", "is_sensitive", "held_sensitive"];

/// The definition of the SQL rule itself, the one live definition that may filter `family_member` on
/// its labels: it joins them with the restriction.
const SQL_RULE: &str = "view family_member_access";

/// A file that deals with relatives.
fn names_relatives() -> Regex {
    Regex::new(r#"FamilyMemberHistory|\bfamily\b|\bMember(?:In)?\b|"member""#).expect("relatives pattern")
}

/// SQL that reads the relative table (not one of its `family_member_*` relations).
fn names_family_member() -> Regex {
    Regex::new(r"(?i)\bfamily_member\b(?:[^_]|$)").expect("table pattern")
}

/// SQL that reads a held relative's labels: `'member'->'sensitivity'` in a review item's payload.
fn reads_held_member_labels() -> Regex {
    Regex::new(r"'member'\s*->>?\s*'sensitivity'").expect("payload pattern")
}

/// SQL that names the relation it reads: a whole query, not a fragment of one.
fn names_relation() -> Regex {
    Regex::new(r"(?i)\b(?:from|join|update|into)\b").expect("relation pattern")
}

/// A Rust string literal as the program sees it: a raw literal as written, an ordinary one with its
/// escapes decoded. A `\` at the end of a line drops the line break and the next line's indent, so
/// `"sensitivity \` + newline + `= '{}'"` reads `sensitivity = '{}'`. A byte or C string reads as its
/// text. None for a literal that is not a string.
fn decode(literal: &str) -> Option<String> {
    let literal = literal
        .strip_prefix("br")
        .or_else(|| literal.strip_prefix("cr"))
        .map(|rest| format!("r{rest}"))
        .unwrap_or_else(|| {
            literal
                .strip_prefix(['b', 'c'])
                .filter(|rest| rest.starts_with('"'))
                .unwrap_or(literal)
                .to_string()
        });
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        if !raw[hashes..].starts_with('"') {
            return None;
        }
        return Some(
            raw.get(hashes + 1..raw.len().saturating_sub(hashes + 1))
                .unwrap_or_default()
                .to_string(),
        );
    }
    let body = literal.strip_prefix('"')?.strip_suffix('"')?;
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
    Some(out)
}

/// One Rust token, comments gone, with the line it starts on. A group holds its tokens.
#[derive(Debug, Clone)]
enum Node {
    Ident(String, usize),
    Punct(char, usize),
    /// A literal as written: `"..."`, `r#"..."#`, `1`, `'c'`.
    Lit(String, usize),
    Group(Delimiter, Vec<Node>, usize),
}

impl Node {
    fn line(&self) -> usize {
        match self {
            Node::Ident(_, l) | Node::Punct(_, l) | Node::Lit(_, l) | Node::Group(_, _, l) => *l,
        }
    }

    fn is_punct(&self, c: char) -> bool {
        matches!(self, Node::Punct(p, _) if *p == c)
    }

    fn is_ident(&self, name: &str) -> bool {
        matches!(self, Node::Ident(i, _) if i == name)
    }
}

/// The tokens of a source file. Every item under `#[cfg(test)]` is dropped wherever it sits (#328
/// review round 5: not only what follows the first test module), and every doc attribute, so a doc
/// comment never reads as SQL. A file the lexer cannot read fails the scan.
fn parse(text: &str, name: &str) -> Vec<Node> {
    let stream: TokenStream = text
        .parse()
        .unwrap_or_else(|e| panic!("the gate scan cannot read {name} as Rust: {e:?}"));
    nodes(stream)
}

fn nodes(stream: TokenStream) -> Vec<Node> {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < trees.len() {
        if let Some((inner, after, body)) = attribute(&trees, i) {
            let is_doc = matches!(body.first(), Some(TokenTree::Ident(id)) if id == "doc");
            let is_test = matches!(
                body.as_slice(),
                [TokenTree::Ident(cfg), TokenTree::Group(args)]
                    if cfg == "cfg" && args.delimiter() == Delimiter::Parenthesis
                        && args.stream().to_string().trim() == "test"
            );
            if is_test && inner {
                // `#![cfg(test)]`: the whole module is test code
                return Vec::new();
            }
            if is_test {
                i = skip_item(&trees, after);
                continue;
            }
            if is_doc {
                i = after;
                continue;
            }
        }
        out.push(node(&trees[i]));
        i += 1;
    }
    out
}

/// The attribute at `i` (`#[...]` or `#![...]`): whether it is inner, the index after it, and its
/// tokens.
fn attribute(trees: &[TokenTree], i: usize) -> Option<(bool, usize, Vec<TokenTree>)> {
    let TokenTree::Punct(hash) = trees.get(i)? else {
        return None;
    };
    if hash.as_char() != '#' {
        return None;
    }
    let inner = matches!(trees.get(i + 1), Some(TokenTree::Punct(bang)) if bang.as_char() == '!');
    let at = i + 1 + usize::from(inner);
    match trees.get(at)? {
        TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket => {
            Some((inner, at + 1, g.stream().into_iter().collect()))
        }
        _ => None,
    }
}

/// The index after the item that starts at `i`: its other attributes, then up to its body or its `;`.
fn skip_item(trees: &[TokenTree], mut i: usize) -> usize {
    while let Some((_, after, _)) = attribute(trees, i) {
        i = after;
    }
    while let Some(tree) = trees.get(i) {
        i += 1;
        match tree {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
            TokenTree::Punct(p) if p.as_char() == ';' => break,
            _ => {}
        }
    }
    i
}

fn node(tree: &TokenTree) -> Node {
    let line = tree.span().start().line;
    match tree {
        TokenTree::Ident(i) => Node::Ident(i.to_string(), line),
        TokenTree::Punct(p) => Node::Punct(p.as_char(), line),
        TokenTree::Literal(l) => Node::Lit(l.to_string(), line),
        TokenTree::Group(g) => Node::Group(g.delimiter(), nodes(g.stream()), line),
    }
}

/// A token of a flattened sequence: a group is its open mark, its tokens and its close mark.
#[derive(Debug, Clone, PartialEq)]
enum Flat {
    Ident(String),
    Punct(char),
    Lit(String),
    Open(Delimiter),
    Close(Delimiter),
}

/// `nodes` as one sequence with each token's line. `braces` false leaves every `{...}` out: a block
/// is a scope of its own ([`label_checks`]).
fn flatten(nodes: &[Node], braces: bool, out: &mut Vec<(Flat, usize)>) {
    for n in nodes {
        match n {
            Node::Ident(i, l) => out.push((Flat::Ident(i.clone()), *l)),
            Node::Punct(p, l) => out.push((Flat::Punct(*p), *l)),
            Node::Lit(s, l) => out.push((Flat::Lit(s.clone()), *l)),
            Node::Group(Delimiter::Brace, _, _) if !braces => {}
            Node::Group(d, inner, l) => {
                out.push((Flat::Open(*d), *l));
                flatten(inner, braces, out);
                out.push((Flat::Close(*d), *l));
            }
        }
    }
}

fn ident(f: Option<&(Flat, usize)>, names: &[&str]) -> bool {
    matches!(f, Some((Flat::Ident(i), _)) if names.contains(&i.as_str()))
}

fn punct(f: Option<&(Flat, usize)>, c: char) -> bool {
    matches!(f, Some((Flat::Punct(p), _)) if *p == c)
}

fn lit_is(f: Option<&(Flat, usize)>, text: &str) -> bool {
    matches!(f, Some((Flat::Lit(l), _)) if decode(l).as_deref() == Some(text))
}

/// The index after the group that opens at `i`, or `i` when no group opens there.
fn after_group(seq: &[(Flat, usize)], i: usize) -> usize {
    let Some((Flat::Open(_), _)) = seq.get(i) else {
        return i;
    };
    let mut depth = 0usize;
    for (k, (f, _)) in seq.iter().enumerate().skip(i) {
        match f {
            Flat::Open(_) => depth += 1,
            Flat::Close(_) => {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    seq.len()
}

/// The label checks in `seq`, as (index of the check's first token, whether it is a `member`'s, the
/// value whose labels it reads): `sensitivity` or `sensitivity(...)` then `.is_empty()` or `.len()`;
/// `get("sensitivity")`; `["sensitivity"]`. The value is the name before the `.` or the `[`, or the
/// first name inside `sensitivity(...)`; None when no name stands there.
fn label_checks_in(seq: &[(Flat, usize)]) -> Vec<(usize, bool, Option<String>)> {
    let name_at = |k: usize| match seq.get(k) {
        Some((Flat::Ident(n), _)) => Some(n.clone()),
        _ => None,
    };
    let before_dot = |i: usize| {
        if i >= 2 && punct(seq.get(i - 1), '.') {
            name_at(i - 2)
        } else {
            None
        }
    };
    let mut found = Vec::new();
    for i in 0..seq.len() {
        if ident(seq.get(i), &["sensitivity"]) {
            let mut k = i + 1;
            if matches!(seq.get(k), Some((Flat::Open(Delimiter::Parenthesis), _))) {
                k = after_group(seq, k);
            }
            if punct(seq.get(k), '.')
                && ident(seq.get(k + 1), &["is_empty", "len"])
                && matches!(seq.get(k + 2), Some((Flat::Open(Delimiter::Parenthesis), _)))
                && matches!(seq.get(k + 3), Some((Flat::Close(Delimiter::Parenthesis), _)))
            {
                let member = i >= 2 && punct(seq.get(i - 1), '.') && ident(seq.get(i - 2), &["member"]);
                let value = if k > i + 1 {
                    (i + 2..k).find_map(name_at)
                } else {
                    before_dot(i)
                };
                found.push((if member { i - 2 } else { i }, member, value));
            }
        }
        if ident(seq.get(i), &["get"])
            && matches!(seq.get(i + 1), Some((Flat::Open(Delimiter::Parenthesis), _)))
            && lit_is(seq.get(i + 2), "sensitivity")
            && matches!(seq.get(i + 3), Some((Flat::Close(Delimiter::Parenthesis), _)))
        {
            found.push((i, false, before_dot(i)));
        }
        if matches!(seq.get(i), Some((Flat::Open(Delimiter::Bracket), _)))
            && lit_is(seq.get(i + 1), "sensitivity")
            && matches!(seq.get(i + 2), Some((Flat::Close(Delimiter::Bracket), _)))
        {
            found.push((i, false, i.checked_sub(1).and_then(name_at)));
        }
    }
    found
}

/// Whether `seq` checks the restriction of `value`, the value a label check reads (#328 review round
/// 14: another value's restriction says nothing about this one): `value.restricted`,
/// `value.is_sensitive()`, `value.get("restricted")`, `value["restricted"]`, or a rule given `value`
/// (`is_sensitive(value)`, `held_sensitive(value)`, `restricted(value)`). A check whose value has no
/// name falls back to [`names_restriction`].
fn restricts(seq: &[(Flat, usize)], value: Option<&str>) -> bool {
    let Some(value) = value else {
        return names_restriction(seq);
    };
    let is_value = |k: usize| ident(seq.get(k), &[value]);
    (0..seq.len()).any(|k| {
        let own = is_value(k)
            && ((punct(seq.get(k + 1), '.') && ident(seq.get(k + 2), RESTRICTION))
                || (punct(seq.get(k + 1), '.')
                    && ident(seq.get(k + 2), &["get"])
                    && matches!(seq.get(k + 3), Some((Flat::Open(Delimiter::Parenthesis), _)))
                    && lit_is(seq.get(k + 4), "restricted"))
                || (matches!(seq.get(k + 1), Some((Flat::Open(Delimiter::Bracket), _)))
                    && lit_is(seq.get(k + 2), "restricted")));
        let given = ident(seq.get(k), RESTRICTION)
            && matches!(seq.get(k + 1), Some((Flat::Open(Delimiter::Parenthesis), _)))
            && (k + 2..after_group(seq, k + 1)).any(is_value);
        own || given
    })
}

/// Whether `seq` names the restriction: an identifier, or a string such as a `"restricted"` key.
fn names_restriction(seq: &[(Flat, usize)]) -> bool {
    let word = Regex::new(r"\brestricted\b").expect("restriction word");
    seq.iter().any(|(f, _)| match f {
        Flat::Ident(i) => RESTRICTION.contains(&i.as_str()),
        Flat::Lit(l) => decode(l).is_some_and(|s| word.is_match(&s)),
        _ => false,
    })
}

/// The label checks without the restriction in one scope (a file's top level or a block), as
/// (line, whether it is a `member`'s, the line its statement starts on). A statement runs up to a `;`
/// or `,` of the scope, or up to a block that ends it; its blocks are scopes of their own. A check
/// passes when its statement names the restriction.
fn label_checks(scope: &[Node], out: &mut Vec<(usize, bool, usize)>) {
    let mut start = 0;
    for i in 0..=scope.len() {
        let ends = match scope.get(i) {
            None => true,
            Some(n) if n.is_punct(';') || n.is_punct(',') => true,
            // a block ends its statement, unless the expression goes on (`else`, `.`, `?`)
            Some(Node::Group(Delimiter::Brace, _, _)) => !scope
                .get(i + 1)
                .is_some_and(|next| next.is_ident("else") || next.is_punct('.') || next.is_punct('?')),
            Some(_) => false,
        };
        if !ends {
            continue;
        }
        let end = (i + 1).min(scope.len());
        let statement = &scope[start..end];
        start = end;
        let mut seq = Vec::new();
        flatten(statement, false, &mut seq);
        let first = statement.first().map_or(0, Node::line);
        for (at, member, value) in label_checks_in(&seq) {
            if !restricts(&seq, value.as_deref()) {
                out.push((seq[at].1, member, first));
            }
        }
        blocks(statement, out);
    }
}

/// [`label_checks`] for every block inside `nodes`, at any depth outside the blocks themselves.
fn blocks(nodes: &[Node], out: &mut Vec<(usize, bool, usize)>) {
    for n in nodes {
        match n {
            Node::Group(Delimiter::Brace, inner, _) => label_checks(inner, out),
            Node::Group(_, inner, _) => blocks(inner, out),
            _ => {}
        }
    }
}

/// Module aliases introduced by `use ...::family as <alias>;` or `use ...::family::<submod> as <alias>;`
/// (excluding `family::gate`). Returns `(alias, target_prefix)` pairs where `target_prefix` starts with `"family"`.
fn module_aliases(nodes: &[Node]) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut collect = |nodes: &[Node], prefix: &[String], out: &mut Vec<(String, Vec<String>)>| {
        fn walk(nodes: &[Node], prefix: &[String], out: &mut Vec<(String, Vec<String>)>) {
            for part in nodes.split(|n| n.is_punct(',')) {
                let mut path = prefix.to_vec();
                let mut iter = part.iter().peekable();
                while let Some(n) = iter.next() {
                    match n {
                        Node::Ident(name, _) if name == "as" => {
                            if let Some(Node::Ident(alias, _)) = iter.next()
                                && alias != "_"
                                && let Some(pos) = path.iter().rposition(|s| s == "family")
                            {
                                let tail = &path[pos..];
                                if tail.get(1).map(String::as_str) != Some("gate") {
                                    out.push((alias.clone(), tail.to_vec()));
                                }
                            }
                            break;
                        }
                        Node::Ident(name, _) if name == "self" => {}
                        Node::Ident(name, _) => path.push(name.clone()),
                        Node::Group(Delimiter::Brace, inner, _) => {
                            walk(inner, &path, out);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        walk(nodes, prefix, out);
    };
    fn scan(
        nodes: &[Node],
        collect: &mut impl FnMut(&[Node], &[String], &mut Vec<(String, Vec<String>)>),
        out: &mut Vec<(String, Vec<String>)>,
    ) {
        for (i, n) in nodes.iter().enumerate() {
            if n.is_ident("use") {
                let end = nodes[i..]
                    .iter()
                    .position(|n| n.is_punct(';'))
                    .map_or(nodes.len(), |p| i + p);
                collect(&nodes[i + 1..end], &[], out);
            }
            if let Node::Group(_, inner, _) = n {
                scan(inner, collect, out);
            }
        }
    }
    scan(nodes, &mut collect, &mut out);
    out
}

/// The ungated reads in `nodes`, by line: a call of one of [`UNGATED`]'s paths, including through
/// module aliases such as `use ownhealth_core::family as relatives; relatives::get(...)`.
fn ungated_calls(nodes: &[Node]) -> Vec<usize> {
    let mut paths: Vec<Vec<String>> = UNGATED
        .iter()
        .map(|p| p.iter().map(|s| (*s).to_string()).collect())
        .collect();
    for (alias, target) in module_aliases(nodes) {
        for base in UNGATED {
            let full: Vec<&str> = if base.first() == Some(&"shared") {
                std::iter::once("family").chain(base.iter().copied()).collect()
            } else {
                base.to_vec()
            };
            if full.len() > target.len() && full[..target.len()].iter().zip(&target).all(|(a, b)| a == b) {
                let mut aliased = vec![alias.clone()];
                aliased.extend(full[target.len()..].iter().map(|s| (*s).to_string()));
                paths.push(aliased);
            }
        }
    }
    let mut seq = Vec::new();
    flatten(nodes, true, &mut seq);
    let mut found = Vec::new();
    for i in 0..seq.len() {
        for path in &paths {
            let mut k = i;
            let mut ok = true;
            for (n, segment) in path.iter().enumerate() {
                if n > 0 {
                    ok &= punct(seq.get(k), ':') && punct(seq.get(k + 1), ':');
                    k += 2;
                }
                ok &= ident(seq.get(k), &[segment.as_str()]);
                k += 1;
            }
            if ok && matches!(seq.get(k), Some((Flat::Open(Delimiter::Parenthesis), _))) {
                found.push(seq[i].1);
            }
        }
    }
    found
}

/// The `use` items in `nodes`, at any depth, that bring one of [`UNGATED`]'s reads into scope by its
/// own name (#328 review round 14): `use ownhealth_core::family::get as get_relative;` makes
/// `get_relative(...)` the read [`ungated_calls`] looks for as `family::get(...)`, and a glob
/// (`family::*`) brings in every read of the module. As (line, the imported path).
fn ungated_imports(nodes: &[Node]) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if n.is_ident("use") {
            let end = nodes[i..]
                .iter()
                .position(|n| n.is_punct(';'))
                .map_or(nodes.len(), |p| i + p);
            let mut leaves = Vec::new();
            use_leaves(&nodes[i + 1..end], &[], &mut leaves);
            for (path, line) in leaves {
                let glob = path.last().is_some_and(|l| l == "*");
                let hit = UNGATED.iter().any(|read| {
                    let read: Vec<String> = read.iter().map(|s| (*s).to_string()).collect();
                    path.ends_with(&read)
                        || (glob && read.len() > 1 && path[..path.len() - 1].ends_with(&read[..read.len() - 1]))
                });
                if hit {
                    found.push((line, path.join("::")));
                }
            }
        }
        if let Node::Group(_, inner, _) = n {
            found.extend(ungated_imports(inner));
        }
    }
    found
}

/// The paths a `use` tree names, each with its line: `a::{b, c::d as e, f::*}` gives `a::b`,
/// `a::c::d` and `a::f::*`. A rename keeps the path it renames.
fn use_leaves(nodes: &[Node], prefix: &[String], out: &mut Vec<(Vec<String>, usize)>) {
    for part in nodes.split(|n| n.is_punct(',')) {
        let mut path = prefix.to_vec();
        let mut line = 0;
        let mut nested = false;
        for n in part {
            match n {
                Node::Ident(name, _) if name == "as" => break,
                Node::Ident(name, l) => {
                    path.push(name.clone());
                    line = *l;
                }
                Node::Punct('*', l) => {
                    path.push("*".into());
                    line = *l;
                }
                Node::Group(Delimiter::Brace, inner, _) => {
                    use_leaves(inner, &path, out);
                    nested = true;
                }
                _ => {}
            }
        }
        if !nested && path.len() > prefix.len() {
            out.push((path, line));
        }
    }
}

/// One string literal of a file: its line, its text as the program sees it, and the function or
/// constant that holds it (None at the top level of an item that is neither).
#[derive(Debug, Clone)]
struct Literal {
    line: usize,
    sql: String,
    owner: Option<String>,
}

/// Whether the item whose keyword (`fn`, `const`, `static`) is `nodes[at]` is `pub`, in any of its
/// forms (`pub`, `pub(crate)`, `pub(super)`), past the qualifiers between (`async`, `const`,
/// `unsafe`, `extern "C"`).
fn is_public(nodes: &[Node], at: usize) -> bool {
    let mut k = at;
    while k > 0 {
        k -= 1;
        match &nodes[k] {
            Node::Ident(q, _) if ["async", "const", "unsafe", "extern"].contains(&q.as_str()) => {}
            Node::Lit(..) | Node::Group(Delimiter::Parenthesis, ..) => {}
            Node::Ident(q, _) => return q == "pub",
            _ => return false,
        }
    }
    false
}

/// Every string literal in `nodes`, with the innermost `pub` `fn` or `const`/`static` that holds
/// it: only a public item can carry a fragment to another file.
fn string_literals(nodes: &[Node], owner: Option<&str>, out: &mut Vec<Literal>) {
    let mut body_of: Option<String> = None;
    let mut constant: Option<String> = None;
    for (i, n) in nodes.iter().enumerate() {
        let name_after = |k: usize| match nodes.get(k) {
            Some(Node::Ident(name, _)) => Some(name.clone()),
            _ => None,
        };
        match n {
            Node::Ident(kw, _) if kw == "fn" => {
                body_of = Some(name_after(i + 1).filter(|_| is_public(nodes, i)).unwrap_or_default());
            }
            // `const NAME` or `static NAME`, never the `static` of a lifetime (`&'static str`)
            Node::Ident(kw, _)
                if (kw == "const" || kw == "static")
                    && constant.is_none()
                    && !(i > 0 && nodes[i - 1].is_punct('\'')) =>
            {
                let next = name_after(i + 1);
                constant = match next.as_deref() {
                    Some("fn") | None => None,
                    Some("mut") => name_after(i + 2),
                    Some(_) => next,
                }
                .map(|name| if is_public(nodes, i) { name } else { String::new() });
            }
            Node::Punct(';', _) => {
                constant = None;
                body_of = None;
            }
            Node::Lit(text, line) => {
                if let Some(sql) = decode(text) {
                    out.push(Literal {
                        line: *line,
                        sql,
                        owner: constant
                            .clone()
                            .or_else(|| owner.map(str::to_string))
                            .filter(|n| !n.is_empty()),
                    });
                }
            }
            Node::Group(Delimiter::Brace, inner, _) if body_of.is_some() => {
                let name = body_of.take().filter(|n| !n.is_empty());
                string_literals(inner, name.as_deref(), out);
            }
            Node::Group(_, inner, _) => {
                let here = constant
                    .clone()
                    .or_else(|| owner.map(str::to_string))
                    .filter(|n| !n.is_empty());
                string_literals(inner, here.as_deref(), out);
            }
            _ => {}
        }
    }
}

/// The word for a relative's labels, as a column of `family_member` or a key of a payload.
const LABELS: &str = "sensitivity";

/// The name a `format!` piece takes in SQL the parser reads: a relation of that name is unknown,
/// so it may be the relative table.
const PIECE: &str = "ohpiece";

/// Text that names the labels at all.
fn names_labels() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)sensitivity").expect("labels pattern"))
}

/// A filter on labels in a fragment of SQL (a `format!` piece, a `const`, a helper's literal), which
/// the parser cannot read alone: a label column compared with the empty array (`'{}'`, or `'{{}}'` in
/// a `format!` string), or counted with `cardinality`, `array_length` or `jsonb_array_length`
/// (including nested arguments such as `cardinality(coalesce(m.sensitivity, '{}'))`).
struct LabelFilter {
    eq: Regex,
    count: Regex,
    label: Regex,
}

impl LabelFilter {
    /// A filter on one of `columns`, or on any column when they are not all known by name.
    fn new(columns: Option<&BTreeSet<String>>) -> Self {
        let word = match columns {
            Some(columns) => format!(
                r"\b(?:{})\b",
                columns.iter().map(|c| regex::escape(c)).collect::<Vec<_>>().join("|")
            ),
            None => r"[\p{L}_][\w$]*".to_string(),
        };
        Self {
            eq: Regex::new(&format!(r#"(?i){word}['"]?\s*(?:=|<>|!=)\s*'\{{\{{?\}}\}}?'"#)).expect("eq pattern"),
            count: Regex::new(r"(?i)\b(?:cardinality|array_length|jsonb_array_length)\s*\(").expect("count pattern"),
            label: Regex::new(&format!("(?i){word}")).expect("label pattern"),
        }
    }

    fn matches(&self, sql: &str) -> bool {
        self.eq.is_match(sql)
            || self
                .count
                .find_iter(sql)
                .any(|m| parenthesised(&sql[m.end() - 1..]).is_some_and(|inner| self.label.is_match(inner)))
    }
}

/// A SQL identifier as PostgreSQL folds it: a quoted one as written, `""` read as `"`; any other in
/// lower case, ASCII letters only (in a UTF-8 database `Ém` and `ém` are two names). A `{piece}`
/// stays as it is.
fn fold(raw: &str) -> String {
    match raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => raw.to_ascii_lowercase(),
    }
}

/// What a relation in scope holds of relatives' labels.
#[derive(Clone, Debug, Default, PartialEq)]
struct Rel {
    /// It reads `family_member`: itself, or through a CTE, a subquery or a table it reads.
    relative: bool,
    cols: Vec<Col>,
}

/// A column of a relation, or a run of them.
#[derive(Clone, Debug, PartialEq)]
enum Col {
    /// A column known by name, and whether its value carries a relative's labels.
    Named(String, bool),
    /// Columns not known by name (a table's own, or a `*` over one): the names among them that carry
    /// labels, or every one of them (`any`).
    Unknown { labels: BTreeSet<String>, any: bool },
}

impl Rel {
    /// A table: `family_member`, whose labels are its `sensitivity`, or another.
    fn table(relative: bool) -> Rel {
        let labels = if relative {
            BTreeSet::from([LABELS.to_string()])
        } else {
            BTreeSet::new()
        };
        Rel {
            relative,
            cols: vec![Col::Unknown { labels, any: false }],
        }
    }

    /// A relation whose columns are not known: all of them carry labels or none does.
    fn opaque(carries: bool) -> Rel {
        Rel {
            relative: false,
            cols: vec![Col::Unknown {
                labels: BTreeSet::new(),
                any: carries,
            }],
        }
    }

    /// Whether `column` of this relation may carry a relative's labels. A relation that reads
    /// relatives counts its `sensitivity` as theirs, wherever that column comes from.
    fn label(&self, column: &str) -> bool {
        (self.relative && column == LABELS)
            || self.cols.iter().any(|c| match c {
                Col::Named(name, carries) => *carries && name == column,
                Col::Unknown { labels, any } => *any || labels.contains(column),
            })
    }

    /// Whether some column carries labels.
    fn carries(&self) -> bool {
        self.cols.iter().any(|c| match c {
            Col::Named(_, carries) => *carries,
            Col::Unknown { labels, any } => *any || !labels.is_empty(),
        })
    }

    /// Whether a whole row of it may hold a relative's labels (`to_jsonb(m)`, `(m).sensitivity`).
    fn row(&self) -> bool {
        self.relative || self.carries()
    }

    /// The relation under a column list (`fm(s)`, `as x(a, b)`): its columns renamed in order. After a
    /// run of columns not known by name the order is lost, so every name left carries labels when any
    /// column from there on does.
    fn renamed(&self, names: &[String]) -> Rel {
        if names.is_empty() {
            return self.clone();
        }
        let (mut cols, mut next, mut lost, mut tainted) = (Vec::new(), 0, false, false);
        for col in &self.cols {
            match col {
                Col::Named(name, carries) if !lost => {
                    cols.push(Col::Named(names.get(next).unwrap_or(name).clone(), *carries));
                    next += 1;
                }
                Col::Named(name, carries) => {
                    tainted |= *carries;
                    cols.push(Col::Named(name.clone(), *carries));
                }
                Col::Unknown { labels, any } => {
                    lost = true;
                    tainted |= *any || !labels.is_empty();
                    cols.push(col.clone());
                }
            }
        }
        if lost {
            cols.extend(names.iter().skip(next).map(|n| Col::Named(n.clone(), tainted)));
        }
        Rel {
            relative: self.relative,
            cols,
        }
    }

    /// `UNION`, `INTERSECT` or `EXCEPT`: the columns take the left branch's names and carry what
    /// either branch carries in that place. When the places cannot be matched, every column may carry
    /// what the right branch carries.
    fn set_op(left: Rel, right: Rel) -> Rel {
        let named = |r: &Rel| r.cols.iter().all(|c| matches!(c, Col::Named(..)));
        let relative = left.relative || right.relative;
        if named(&left) && named(&right) && left.cols.len() == right.cols.len() {
            let cols = left
                .cols
                .iter()
                .zip(&right.cols)
                .map(|(l, r)| match (l, r) {
                    (Col::Named(name, a), Col::Named(_, b)) => Col::Named(name.clone(), *a || *b),
                    _ => l.clone(),
                })
                .collect();
            return Rel { relative, cols };
        }
        let mut cols = left.cols;
        if right.carries() {
            cols.push(Col::Unknown {
                labels: BTreeSet::new(),
                any: true,
            });
        }
        Rel { relative, cols }
    }

    /// The relations of a join under the join's own alias.
    fn joined(rels: &[(String, Rel)]) -> Rel {
        Rel {
            relative: rels.iter().any(|(_, r)| r.relative),
            cols: rels.iter().flat_map(|(_, r)| r.cols.iter().cloned()).collect(),
        }
    }
}

/// The names one query level binds, inside the levels around it. A CTE is found by its name, a
/// relation by its alias (or its own name, without one), the innermost first.
#[derive(Default)]
struct Scope<'p> {
    parent: Option<&'p Scope<'p>>,
    ctes: Vec<(String, Rel)>,
    rels: Vec<(String, Rel)>,
}

impl Scope<'_> {
    fn child(&self) -> Scope<'_> {
        Scope {
            parent: Some(self),
            ctes: Vec::new(),
            rels: Vec::new(),
        }
    }

    fn cte(&self, name: &str) -> Option<&Rel> {
        let mut at = Some(self);
        while let Some(scope) = at {
            if let Some((_, rel)) = scope.ctes.iter().rev().find(|(n, _)| n == name) {
                return Some(rel);
            }
            at = scope.parent;
        }
        None
    }

    fn rel(&self, alias: &str) -> Option<&Rel> {
        let mut at = Some(self);
        while let Some(scope) = at {
            if let Some((_, rel)) = scope.rels.iter().rev().find(|(n, _)| n == alias) {
                return Some(rel);
            }
            at = scope.parent;
        }
        None
    }

    /// Whether an unqualified `column` may be a label column: some relation in scope, at any level,
    /// has it as one. With no relation in scope at all, `sensitivity` is someone's labels.
    fn unqualified(&self, column: &str) -> bool {
        let (mut at, mut seen) = (Some(self), false);
        while let Some(scope) = at {
            for (_, rel) in &scope.rels {
                seen = true;
                if rel.label(column) {
                    return true;
                }
            }
            at = scope.parent;
        }
        !seen && column == LABELS
    }
}

/// `q.column`: the relation `q` names, or, when nothing in scope has that name (an alias filled in
/// at run time, a trigger's row, a name the query does not bind), a column named `sensitivity`.
fn qualified(scope: &Scope<'_>, q: &str, column: &str) -> bool {
    scope.rel(q).map_or(column == LABELS, |rel| rel.label(column))
}

/// The kind and fields of a parse tree node (`{"node": {"SelectStmt": {...}}}`).
fn kind(v: &Value) -> Option<(&str, &Value)> {
    let (k, fields) = v.get("node")?.as_object()?.iter().next()?;
    Some((k.as_str(), fields))
}

fn present(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| !v.is_null())
}

fn items(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// A `String` node's text.
fn text(v: &Value) -> Option<&str> {
    match kind(v) {
        Some(("String", s)) => s.get("sval")?.as_str(),
        _ => None,
    }
}

fn texts(v: Option<&Value>) -> Vec<String> {
    items(v).iter().filter_map(text).map(str::to_string).collect()
}

/// An `Alias`: its name, and its column list.
fn alias_of(alias: Option<&Value>) -> (Option<String>, Vec<String>) {
    let Some(alias) = present(alias) else {
        return (None, Vec::new());
    };
    (
        alias["aliasname"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        texts(alias.get("colnames")),
    )
}

/// The name PostgreSQL gives an output column that has none of its own.
fn output_name(v: &Value) -> Option<String> {
    match kind(v)? {
        ("ColumnRef", c) => items(c.get("fields")).iter().rev().find_map(text).map(str::to_string),
        ("FuncCall", f) => items(f.get("funcname")).iter().rev().find_map(text).map(str::to_string),
        ("AIndirection", a) => items(a.get("indirection"))
            .iter()
            .rev()
            .find_map(text)
            .map(str::to_string),
        ("TypeCast", t) => present(t.get("arg")).and_then(output_name),
        _ => None,
    }
}

/// The empty array: `'{}'` (or `'{{}}'`, a `format!` string's), cast or not, or `array[]`.
fn empty_array(v: Option<&Value>) -> bool {
    match present(v).and_then(kind) {
        Some(("AConst", c)) => c.pointer("/val/Sval/sval").and_then(Value::as_str).is_some_and(|s| {
            let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
            s == "{}" || s == "{{}}"
        }),
        Some(("TypeCast", t)) => empty_array(t.get("arg")),
        Some(("AArrayExpr", a)) => items(a.get("elements")).is_empty(),
        _ => false,
    }
}

/// The names a query reads from outside itself, as `t:` a relation (a CTE when one has the name),
/// `q:` a qualifier, `c:` an unqualified column. Two reads of a query whose outside answers the same
/// for each give the same result.
fn references(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Array(list) => list.iter().for_each(|x| references(x, out)),
        Value::Object(map) => {
            match kind(v) {
                Some(("RangeVar", r)) if r["schemaname"].as_str().unwrap_or_default().is_empty() => {
                    out.insert(format!("t:{}", r["relname"].as_str().unwrap_or_default()));
                }
                Some(("ColumnRef", c)) => {
                    let fields: Vec<Option<&str>> = items(c.get("fields")).iter().map(text).collect();
                    match fields.as_slice() {
                        [Some(name)] => {
                            out.insert(format!("c:{name}"));
                        }
                        [.., Some(q), _] => {
                            out.insert(format!("q:{q}"));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            map.values().for_each(|x| references(x, out));
        }
        _ => {}
    }
}

/// The statements of `sql` as PostgreSQL's parser reads them, as a JSON tree. None when it cannot.
fn parse_tree(sql: &str) -> Option<Value> {
    let parsed = pg_query::parse(sql).ok()?;
    Some(serde_json::to_value(&parsed.protobuf).expect("a parse tree serializes"))
}

/// Every query of a PL/pgSQL function's parse tree: each statement's and each expression's.
fn plpgsql_queries(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            if let Some(query) = map
                .get("PLpgSQL_expr")
                .and_then(|e| e.get("query"))
                .and_then(Value::as_str)
            {
                out.push(query.to_string());
            }
            map.values().for_each(|x| plpgsql_queries(x, out));
        }
        Value::Array(list) => list.iter().for_each(|x| plpgsql_queries(x, out)),
        _ => {}
    }
}

/// A function's or a `DO` block's `LANGUAGE` and body (`AS`).
fn definition(options: &[Value]) -> (Option<String>, Option<String>) {
    let (mut language, mut body) = (None, None);
    for option in options {
        let Some(("DefElem", d)) = kind(option) else {
            continue;
        };
        let arg = present(d.get("arg"));
        match d["defname"].as_str() {
            Some("language") => language = arg.and_then(text).map(str::to_ascii_lowercase),
            Some("as") => {
                body = arg
                    .and_then(|a| match kind(a) {
                        Some(("List", l)) => items(l.get("items")).first().and_then(text),
                        _ => text(a),
                    })
                    .map(str::to_string);
            }
            _ => {}
        }
    }
    (language, body)
}

/// One reading of SQL by its parse tree: every query level's CTEs, relations and aliases bound as
/// PostgreSQL binds them, each column traced to whether it carries a relative's labels.
#[derive(Default)]
struct Walk {
    /// A filter on a relative's labels.
    filters: bool,
    /// SQL inside (a function body, a string that holds SQL) that names the labels and cannot be read.
    unreadable: bool,
    /// Every name a relation that holds relatives' labels takes, at any level.
    aliases: BTreeMap<String, Rel>,
    /// Per open query level, whether it reads relatives.
    reads: Vec<bool>,
    /// A query's result by its node and what it reads from outside ([`references`]), so a nested
    /// `WITH RECURSIVE` is read once per outside, not once per pass of each level around it.
    memo: HashMap<(usize, String), Rel>,
    refs: HashMap<usize, BTreeSet<String>>,
}

impl Walk {
    fn mark(&mut self) {
        if let Some(reads) = self.reads.last_mut() {
            *reads = true;
        }
    }

    /// Every statement of a parse tree of `sql`.
    fn tree(&mut self, tree: &Value, sql: &str) {
        // node addresses are this tree's only
        let saved = (std::mem::take(&mut self.memo), std::mem::take(&mut self.refs));
        for raw in items(tree.get("stmts")) {
            let start = raw["stmt_location"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let len = raw["stmt_len"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            let end = if len == 0 { sql.len() } else { start + len };
            if let Some(stmt) = present(raw.get("stmt")) {
                self.statement(stmt, sql.get(start..end).unwrap_or(sql));
            }
        }
        (self.memo, self.refs) = saved;
    }

    fn statement(&mut self, stmt: &Value, sql: &str) {
        let root = Scope::default();
        match kind(stmt) {
            Some(("CreateFunctionStmt", f)) => {
                self.expr(f.get("sql_body"), &root);
                self.expr(f.get("parameters"), &root);
                let (language, body) = definition(items(f.get("options")));
                if let Some(body) = body {
                    self.body(language.as_deref().unwrap_or("sql"), &body, sql);
                }
            }
            Some(("DoStmt", d)) => {
                let (language, body) = definition(items(d.get("args")));
                if let Some(body) = body {
                    let wrapped =
                        format!("create function oh_do() returns void language plpgsql as $oh_do${body}$oh_do$");
                    self.body(language.as_deref().unwrap_or("plpgsql"), &body, &wrapped);
                }
            }
            _ => {
                self.value(stmt, &root);
            }
        }
    }

    /// A function's body: SQL is read as SQL, PL/pgSQL statement by statement, any other language
    /// cannot be read.
    fn body(&mut self, language: &str, body: &str, definition: &str) {
        match language {
            "sql" => self.embedded(body),
            "plpgsql" => match pg_query::parse_plpgsql(definition) {
                Ok(function) => {
                    let mut queries = Vec::new();
                    plpgsql_queries(&function, &mut queries);
                    for query in queries {
                        self.plpgsql_query(&query);
                    }
                }
                Err(_) => self.unreadable |= names_labels().is_match(body),
            },
            _ => self.unreadable |= names_labels().is_match(body),
        }
    }

    /// SQL held in a string: a function's body, or a constant a statement runs (`EXECUTE`).
    fn embedded(&mut self, sql: &str) {
        match parse_tree(sql) {
            Some(tree) => self.tree(&tree, sql),
            None => self.unreadable |= names_labels().is_match(sql),
        }
    }

    /// A PL/pgSQL query: a statement, an expression (read as `select <expression>`), or an
    /// assignment's value.
    fn plpgsql_query(&mut self, query: &str) {
        static TARGET: OnceLock<Regex> = OnceLock::new();
        let target = TARGET.get_or_init(|| {
            Regex::new(r"^\s*[\p{L}_][\w$]*(?:\s*\.\s*[\p{L}_][\w$]*)*(?:\s*\[[^\]]*\])*\s*:?=\s*")
                .expect("assignment pattern")
        });
        let mut candidates = vec![query.to_string(), format!("select {query}")];
        if let Some(m) = target.find(query) {
            candidates.push(format!("select {}", &query[m.end()..]));
        }
        for candidate in candidates {
            if let Some(tree) = parse_tree(&candidate) {
                self.tree(&tree, &candidate);
                return;
            }
        }
        self.unreadable |= names_labels().is_match(query);
    }

    /// The query `node` names, read inside `scope`.
    fn query(&mut self, node: Option<&Value>, scope: &Scope<'_>) -> Rel {
        match present(node).and_then(kind) {
            Some((k, q)) => self.query_of(k, q, scope),
            None => Rel::default(),
        }
    }

    fn query_of(&mut self, k: &str, q: &Value, scope: &Scope<'_>) -> Rel {
        let key = (std::ptr::from_ref(q) as usize, self.outside(q, scope));
        if let Some(rel) = self.memo.get(&key) {
            return rel.clone();
        }
        self.reads.push(false);
        let mut rel = if k == "SelectStmt" {
            self.select(q, scope)
        } else {
            self.dml(k, q, scope)
        };
        rel.relative |= self.reads.pop().unwrap_or(false);
        self.memo.insert(key, rel.clone());
        rel
    }

    /// What `q` reads from outside, as `scope` answers it.
    fn outside(&mut self, q: &Value, scope: &Scope<'_>) -> String {
        let refs = self.refs.entry(std::ptr::from_ref(q) as usize).or_insert_with(|| {
            let mut out = BTreeSet::new();
            references(q, &mut out);
            out
        });
        let mut key = String::new();
        for r in refs.iter() {
            let (what, name) = r.split_at(2);
            let answer = match what {
                "t:" => format!("{:?}", scope.cte(name)),
                "q:" => format!("{:?}", scope.rel(name)),
                _ => format!("{} {:?}", scope.unqualified(name), scope.rel(name)),
            };
            key.push_str(&format!("{r}={answer};"));
        }
        key
    }

    fn select(&mut self, q: &Value, outer: &Scope<'_>) -> Rel {
        let mut scope = outer.child();
        self.with(present(q.get("with_clause")), &mut scope);
        if q["op"].as_i64().unwrap_or(0) > 1 {
            // UNION, INTERSECT, EXCEPT: each branch is a query level of its own
            let left = present(q.get("larg")).map_or_else(Rel::default, |l| self.query_of("SelectStmt", l, &scope));
            let right = present(q.get("rarg")).map_or_else(Rel::default, |r| self.query_of("SelectStmt", r, &scope));
            for clause in ["sort_clause", "limit_offset", "limit_count"] {
                self.expr(q.get(clause), &scope);
            }
            return Rel::set_op(left, right);
        }
        for item in items(q.get("from_clause")) {
            self.relation_item(item, &mut scope);
        }
        let mut cols = Vec::new();
        for row in items(q.get("values_lists")) {
            let values = match kind(row) {
                Some(("List", l)) => items(l.get("items")),
                _ => &[],
            };
            for (i, v) in values.iter().enumerate() {
                let carries = self.value(v, &scope);
                match cols.get_mut(i) {
                    Some(Col::Named(_, c)) => *c |= carries,
                    _ => cols.push(Col::Named(format!("column{}", i + 1), carries)),
                }
            }
        }
        for target in items(q.get("target_list")) {
            let targeted = self.target(target, &scope);
            cols.extend(targeted);
        }
        for clause in [
            "where_clause",
            "group_clause",
            "having_clause",
            "window_clause",
            "sort_clause",
            "limit_offset",
            "limit_count",
            "distinct_clause",
        ] {
            self.expr(q.get(clause), &scope);
        }
        Rel { relative: false, cols }
    }

    /// `INSERT`, `UPDATE`, `DELETE`, `MERGE`: its target, the relations it reads, and what it
    /// returns.
    fn dml(&mut self, k: &str, q: &Value, outer: &Scope<'_>) -> Rel {
        let mut scope = outer.child();
        self.with(present(q.get("with_clause")), &mut scope);
        if k == "InsertStmt" {
            let rel = self.query(q.get("select_stmt"), &scope);
            if rel.relative {
                self.mark();
            }
        }
        if let Some(target) = present(q.get("relation")) {
            // a target is a table, never a CTE
            let (name, rel) = self.range_var(target, &scope, false);
            if k == "InsertStmt" {
                // `ON CONFLICT ... DO UPDATE` reads the proposed row as `excluded`
                self.bind(&mut scope, "excluded".to_string(), rel.clone());
            }
            self.bind(&mut scope, name, rel);
        }
        for clause in ["from_clause", "using_clause"] {
            for item in items(q.get(clause)) {
                self.relation_item(item, &mut scope);
            }
        }
        if let Some(source) = present(q.get("source_relation")) {
            self.relation_item(source, &mut scope);
        }
        for clause in [
            "where_clause",
            "target_list",
            "on_conflict_clause",
            "join_condition",
            "merge_when_clauses",
        ] {
            self.expr(q.get(clause), &scope);
        }
        let mut cols = Vec::new();
        for target in items(q.get("returning_list")) {
            let targeted = self.target(target, &scope);
            cols.extend(targeted);
        }
        Rel { relative: false, cols }
    }

    /// A `WITH` clause: each CTE sees the ones before it, and in `WITH RECURSIVE` every one of the
    /// clause, read again until what each holds settles.
    fn with(&mut self, clause: Option<&Value>, scope: &mut Scope<'_>) {
        let Some(clause) = clause else {
            return;
        };
        let ctes: Vec<(String, &Value)> = items(clause.get("ctes"))
            .iter()
            .filter_map(|c| match kind(c) {
                Some(("CommonTableExpr", c)) => Some((c["ctename"].as_str().unwrap_or_default().to_string(), c)),
                _ => None,
            })
            .collect();
        if !clause["recursive"].as_bool().unwrap_or(false) {
            for (name, cte) in ctes {
                let rel = self.cte(cte, scope);
                scope.ctes.push((name, rel));
            }
            return;
        }
        let first = scope.ctes.len();
        scope
            .ctes
            .extend(ctes.iter().map(|(name, _)| (name.clone(), Rel::default())));
        for _ in 0..2 * ctes.len() + 2 {
            let mut changed = false;
            for (i, (_, cte)) in ctes.iter().enumerate() {
                let rel = self.cte(cte, scope);
                if scope.ctes[first + i].1 != rel {
                    scope.ctes[first + i].1 = rel;
                    changed = true;
                }
            }
            if !changed {
                return;
            }
        }
        // never settled: each may hold anything
        for (_, rel) in &mut scope.ctes[first..] {
            *rel = Rel {
                relative: true,
                ..Rel::opaque(true)
            };
        }
    }

    /// A CTE's body under its column list, with the columns `SEARCH` and `CYCLE` add.
    fn cte(&mut self, cte: &Value, scope: &Scope<'_>) -> Rel {
        let mut rel = self
            .query(cte.get("ctequery"), scope)
            .renamed(&texts(cte.get("aliascolnames")));
        if let Some(search) = present(cte.get("search_clause")) {
            let carries = texts(search.get("search_col_list")).iter().any(|c| rel.label(c));
            let seq = search["search_seq_column"].as_str().unwrap_or_default().to_string();
            rel.cols.push(Col::Named(seq, carries));
        }
        if let Some(cycle) = present(cte.get("cycle_clause")) {
            let carries = texts(cycle.get("cycle_col_list")).iter().any(|c| rel.label(c));
            let mark = cycle["cycle_mark_column"].as_str().unwrap_or_default().to_string();
            let path = cycle["cycle_path_column"].as_str().unwrap_or_default().to_string();
            rel.cols.push(Col::Named(mark, false));
            rel.cols.push(Col::Named(path, carries));
        }
        rel
    }

    /// A table or a CTE by its name (a schema-qualified name is a table), under its alias.
    fn range_var(&mut self, f: &Value, scope: &Scope<'_>, ctes: bool) -> (String, Rel) {
        let relname = f["relname"].as_str().unwrap_or_default();
        let cte = if ctes && f["schemaname"].as_str().unwrap_or_default().is_empty() {
            scope.cte(relname)
        } else {
            None
        };
        let rel = match cte {
            Some(rel) => rel.clone(),
            None => Rel::table(relname == "family_member" || relname.starts_with(PIECE)),
        };
        if rel.relative {
            self.mark();
        }
        let (alias, names) = alias_of(f.get("alias"));
        (alias.unwrap_or_else(|| relname.to_string()), rel.renamed(&names))
    }

    fn bind(&mut self, scope: &mut Scope<'_>, name: String, rel: Rel) {
        if rel.row() {
            let known = self.aliases.entry(name.clone()).or_default();
            known.relative |= rel.relative;
            known.cols.extend(rel.cols.iter().cloned());
        }
        scope.rels.push((name, rel));
    }

    /// One item of a `FROM` list (or `USING`, or `MERGE`'s source).
    fn relation_item(&mut self, item: &Value, scope: &mut Scope<'_>) {
        let Some((k, f)) = kind(item) else {
            return;
        };
        match k {
            "RangeVar" => {
                let (name, rel) = self.range_var(f, scope, true);
                self.bind(scope, name, rel);
            }
            "RangeSubselect" => {
                let rel = if f["lateral"].as_bool().unwrap_or(false) {
                    self.query(f.get("subquery"), scope)
                } else {
                    // a subquery sees the levels around this one, not its siblings
                    let around = Scope {
                        parent: scope.parent,
                        ctes: scope.ctes.clone(),
                        rels: Vec::new(),
                    };
                    self.query(f.get("subquery"), &around)
                };
                if rel.relative {
                    self.mark();
                }
                let (name, names) = alias_of(f.get("alias"));
                self.bind(scope, name.unwrap_or_default(), rel.renamed(&names));
            }
            "JoinExpr" => {
                let first = scope.rels.len();
                for side in ["larg", "rarg"] {
                    if let Some(side) = present(f.get(side)) {
                        self.relation_item(side, scope);
                    }
                }
                self.expr(f.get("quals"), scope);
                let joined = Rel::joined(&scope.rels[first..]);
                for key in ["alias", "join_using_alias"] {
                    if let (Some(name), names) = alias_of(f.get(key)) {
                        self.bind(scope, name, joined.renamed(&names));
                    }
                }
            }
            "RangeFunction" => {
                let carries = self.expr(f.get("functions"), scope);
                let (name, names) = alias_of(f.get("alias"));
                let name = name.or_else(|| {
                    items(f.get("functions")).iter().find_map(|l| match kind(l) {
                        Some(("List", l)) => items(l.get("items")).first().and_then(output_name),
                        _ => None,
                    })
                });
                self.bind(scope, name.unwrap_or_default(), Rel::opaque(carries).renamed(&names));
            }
            "RangeTableSample" => {
                if let Some(relation) = present(f.get("relation")) {
                    self.relation_item(relation, scope);
                }
                self.expr(f.get("args"), scope);
            }
            _ => {
                // a table function (`XMLTABLE`, `JSON_TABLE`): its columns carry what it reads
                let carries = self.value(f, scope);
                let (name, names) = alias_of(f.get("alias"));
                self.bind(scope, name.unwrap_or_default(), Rel::opaque(carries).renamed(&names));
            }
        }
    }

    /// One output column, or the columns a `*` gives.
    fn target(&mut self, t: &Value, scope: &Scope<'_>) -> Vec<Col> {
        let Some(("ResTarget", r)) = kind(t) else {
            self.value(t, scope);
            return Vec::new();
        };
        let val = present(r.get("val"));
        if let Some(("ColumnRef", c)) = val.and_then(kind) {
            let fields: Vec<Option<&str>> = items(c.get("fields")).iter().map(text).collect();
            if fields.last() == Some(&None) {
                return match fields.len() {
                    1 => scope
                        .rels
                        .iter()
                        .flat_map(|(_, rel)| rel.cols.iter().cloned())
                        .collect(),
                    n => match fields[n - 2].and_then(|q| scope.rel(q)) {
                        Some(rel) => rel.cols.clone(),
                        None => vec![Col::Unknown {
                            labels: BTreeSet::from([LABELS.to_string()]),
                            any: false,
                        }],
                    },
                };
            }
        }
        let carries = self.expr(val, scope);
        let name = r["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .or_else(|| val.and_then(output_name))
            .unwrap_or_else(|| "?column?".to_string());
        vec![Col::Named(name, carries)]
    }

    fn expr(&mut self, node: Option<&Value>, scope: &Scope<'_>) -> bool {
        node.is_some_and(|v| self.value(v, scope))
    }

    /// Every node under `v`, read in `scope`: whether its value may carry a relative's labels.
    fn value(&mut self, v: &Value, scope: &Scope<'_>) -> bool {
        match v {
            Value::Array(list) => {
                let mut carries = false;
                for x in list {
                    carries |= self.value(x, scope);
                }
                carries
            }
            Value::Object(map) => match kind(v) {
                Some((k, n)) => self.node(k, n, scope),
                None => {
                    let mut carries = false;
                    for x in map.values() {
                        carries |= self.value(x, scope);
                    }
                    carries
                }
            },
            _ => false,
        }
    }

    fn node(&mut self, k: &str, n: &Value, scope: &Scope<'_>) -> bool {
        match k {
            "ColumnRef" => {
                let fields: Vec<Option<&str>> = items(n.get("fields")).iter().map(text).collect();
                match fields.as_slice() {
                    // a column, or a whole row
                    [Some(c)] => scope.unqualified(c) || scope.rel(c).is_some_and(Rel::row),
                    [.., Some(q), Some(c)] => qualified(scope, q, c),
                    [.., Some(q), None] => scope.rel(q).is_none_or(Rel::row),
                    _ => false,
                }
            }
            "AIndirection" => {
                // `(m).sensitivity`: a field of a row is that relation's column. A row no relation in
                // scope names (a trigger's `(new)`) is read as `new.sensitivity` is.
                let rest = self.expr(n.get("arg"), scope) | self.expr(n.get("indirection"), scope);
                let row = match present(n.get("arg")).and_then(kind) {
                    Some(("ColumnRef", c)) => items(c.get("fields")).iter().map(text).collect::<Vec<_>>(),
                    _ => Vec::new(),
                };
                let field = items(n.get("indirection")).iter().find_map(text);
                match (row.as_slice(), field) {
                    ([Some(q)], Some(field)) if scope.rel(q).is_some() => qualified(scope, q, field),
                    ([Some(q)], Some(field)) => rest || qualified(scope, q, field),
                    _ => rest,
                }
            }
            "SubLink" => {
                let test = self.expr(n.get("testexpr"), scope);
                let sub = self.query(n.get("subselect"), scope);
                if sub.relative {
                    self.mark();
                }
                test | sub.carries()
            }
            "SelectStmt" | "InsertStmt" | "UpdateStmt" | "DeleteStmt" | "MergeStmt" => {
                let rel = self.query_of(k, n, scope);
                if rel.relative {
                    self.mark();
                }
                rel.carries()
            }
            // a relation named outside a `FROM` list
            "RangeVar" => self.range_var(n, scope, true).1.row(),
            "FuncCall" => {
                let args = self.expr(n.get("args"), scope);
                for clause in ["agg_order", "agg_filter", "over"] {
                    self.expr(n.get(clause), scope);
                }
                let name = items(n.get("funcname")).iter().rev().find_map(text).unwrap_or_default();
                if args && ["cardinality", "array_length", "jsonb_array_length"].contains(&name) {
                    self.filters = true;
                }
                args
            }
            "AExpr" if concatenation(n) => {
                // a string built with `||` (one a statement may `EXECUTE`) is read whole: its
                // constant parts joined, as the `AConst` rule reads one string. When a part is not
                // a constant the SQL cannot be read, so naming the table and its labels fails.
                let mut parts = Vec::new();
                operands(n, &mut parts);
                let (mut carries, mut joined, mut constant) = (false, String::new(), true);
                for part in parts {
                    carries |= self.value(part, scope);
                    match string_constant(part) {
                        Some(s) => joined.push_str(s),
                        None => {
                            constant = false;
                            joined.push(' ');
                        }
                    }
                }
                if names_labels().is_match(&joined) && names_family_member().is_match(&joined) {
                    if constant {
                        self.embedded(&joined);
                    } else {
                        self.unreadable = true;
                    }
                }
                carries
            }
            "AExpr" => {
                let (left, right) = (self.expr(n.get("lexpr"), scope), self.expr(n.get("rexpr"), scope));
                let op = items(n.get("name")).iter().rev().find_map(text).unwrap_or_default();
                // `=`, `<>` (and `!=`), `is [not] distinct from`
                let compares = matches!(n["kind"].as_i64(), Some(1 | 4 | 5)) && (op == "=" || op == "<>");
                if compares && ((left && empty_array(n.get("rexpr"))) || (right && empty_array(n.get("lexpr")))) {
                    self.filters = true;
                }
                left | right
            }
            "AConst" => {
                // a string that holds SQL on relatives' labels (one a statement may `EXECUTE`) is
                // read as SQL
                if let Some(sql) = n.pointer("/val/Sval/sval").and_then(Value::as_str)
                    && names_labels().is_match(sql)
                    && names_family_member().is_match(sql)
                {
                    self.embedded(sql);
                }
                false
            }
            _ => self.value(n, scope),
        }
    }
}

/// Whether an `AExpr` is a binary `||`.
fn concatenation(e: &Value) -> bool {
    e["kind"].as_i64() == Some(1)
        && present(e.get("lexpr")).is_some()
        && items(e.get("name")).iter().rev().find_map(text) == Some("||")
}

/// The operands of a run of `||` in order: `'a' || x || 'b'` is `'a'`, `x`, `'b'`.
fn operands<'v>(e: &'v Value, out: &mut Vec<&'v Value>) {
    for side in ["lexpr", "rexpr"] {
        let Some(operand) = present(e.get(side)) else {
            continue;
        };
        match kind(operand) {
            Some(("AExpr", inner)) if concatenation(inner) => operands(inner, out),
            _ => out.push(operand),
        }
    }
}

/// A string constant's text, cast or not (`'a'`, `'a'::text`).
fn string_constant(v: &Value) -> Option<&str> {
    match kind(v)? {
        ("AConst", c) => c.pointer("/val/Sval/sval").and_then(Value::as_str),
        ("TypeCast", c) => present(c.get("arg")).and_then(string_constant),
        _ => None,
    }
}

/// `sql` with each `format!` piece outside a quote or a comment filled in: a name no relation has
/// (`ohpiece<n>`), or, when `fill` is false, nothing. `{{` and `}}` are a brace. None when
/// PostgreSQL's scanner cannot cut `sql`.
fn with_pieces(sql: &str, fill: bool) -> Option<String> {
    use pg_query::protobuf::Token;
    static PIECE_RE: OnceLock<Regex> = OnceLock::new();
    let piece = PIECE_RE.get_or_init(|| {
        Regex::new(r"\{\{|\}\}|\{(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]*)(?::[^{}]*)?\}").expect("piece pattern")
    });
    let quoted: Vec<(usize, usize)> = pg_query::scan(sql)
        .ok()?
        .tokens
        .iter()
        .filter_map(|t| {
            let (start, end) = (usize::try_from(t.start).ok()?, usize::try_from(t.end).ok()?);
            let constant = [
                Token::Sconst,
                Token::Usconst,
                Token::Bconst,
                Token::Xconst,
                Token::Uident,
                Token::SqlComment,
                Token::CComment,
            ]
            .iter()
            .any(|k| t.token == *k as i32);
            let quoted_name = t.token == Token::Ident as i32 && sql.get(start..).is_some_and(|s| s.starts_with('"'));
            (constant || quoted_name).then_some((start, end))
        })
        .collect();
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for (n, found) in piece.find_iter(sql).enumerate() {
        if quoted.iter().any(|&(s, e)| found.start() >= s && found.start() < e) {
            continue;
        }
        out.push_str(&sql[last..found.start()]);
        last = found.end();
        match found.as_str() {
            "{{" => out.push('{'),
            "}}" => out.push('}'),
            _ if fill => out.push_str(&format!("{PIECE}{n}")),
            _ => out.push(' '),
        }
    }
    out.push_str(&sql[last..]);
    Some(out)
}

/// What the SQL rule finds in one text.
#[derive(Debug, Default)]
struct Reading {
    /// The parser read it.
    parsed: bool,
    /// It filters a relative on its labels.
    filters: bool,
    /// SQL inside it names the labels and cannot be read.
    unreadable: bool,
    /// The names it gives relations that hold relatives' labels.
    aliases: BTreeMap<String, Rel>,
}

/// Read `sql` with PostgreSQL's parser, its `format!` pieces filled in when `pieces` (a Rust
/// literal; a migration has none): as names first, then as nothing (`$1{filter}`).
fn read_sql(sql: &str, pieces: bool) -> Reading {
    let texts: Vec<String> = if pieces {
        [true, false]
            .into_iter()
            .filter_map(|fill| with_pieces(sql, fill))
            .collect()
    } else {
        vec![sql.to_string()]
    };
    for text in texts {
        if let Some(tree) = parse_tree(&text) {
            let mut walk = Walk::default();
            walk.tree(&tree, &text);
            return Reading {
                parsed: true,
                filters: walk.filters,
                unreadable: walk.unreadable,
                aliases: walk.aliases,
            };
        }
    }
    Reading::default()
}

/// The names a file's relative queries give the relations that hold relatives' labels.
#[derive(Debug, Default)]
struct Aliases {
    names: BTreeMap<String, Rel>,
    /// A query on `family_member` the parser cannot read: any name may be one.
    unknown: bool,
}

impl Aliases {
    fn merge(&mut self, names: BTreeMap<String, Rel>) {
        for (name, rel) in names {
            let known = self.names.entry(name).or_default();
            known.relative |= rel.relative;
            known.cols.extend(rel.cols);
        }
    }

    /// The columns a fragment may read labels from: `sensitivity`, and each name a query gives a
    /// label column. None when some relation's label columns are not known by name.
    fn columns(&self) -> Option<BTreeSet<String>> {
        let mut out = BTreeSet::from([LABELS.to_string()]);
        for rel in self.names.values() {
            for col in &rel.cols {
                match col {
                    Col::Named(name, true) => {
                        out.insert(name.clone());
                    }
                    Col::Named(..) => {}
                    Col::Unknown { any: true, .. } => return None,
                    Col::Unknown { labels, .. } => out.extend(labels.iter().cloned()),
                }
            }
        }
        Some(out)
    }

    fn filter(&self) -> LabelFilter {
        LabelFilter::new(self.columns().as_ref())
    }
}

/// Whether fragment `sql` (a filter on labels, [`LabelFilter`]) can filter one of `aliases`: a label
/// column it reads is unqualified, is qualified at run time (`{a}`), or is qualified by a name the
/// file's queries give a relation that holds that column as labels.
fn filters_alias(sql: &str, aliases: &Aliases) -> bool {
    static QUALIFIER: OnceLock<Regex> = OnceLock::new();
    static WORD: OnceLock<Regex> = OnceLock::new();
    if aliases.unknown {
        return true;
    }
    let qualifier = QUALIFIER.get_or_init(|| {
        Regex::new(r#"(\{[^{}]*\}|"(?:""|[^"])+"|\b[\p{L}_][\w$]*)\s*\.\s*"?$"#).expect("qualifier pattern")
    });
    let word = WORD.get_or_init(|| Regex::new(r"[\p{L}_][\w$]*").expect("word pattern"));
    let columns = aliases.columns();
    word.find_iter(sql).any(|w| {
        let column = w.as_str().to_ascii_lowercase();
        if columns.as_ref().is_some_and(|c| !c.contains(&column)) {
            return false;
        }
        match qualifier.captures(&sql[..w.start()]) {
            None => column == LABELS || aliases.names.values().any(|r| r.label(&column)),
            Some(c) => {
                let q = fold(&c[1]);
                q.starts_with('{') || aliases.names.get(&q).is_some_and(|r| r.label(&column))
            }
        }
    })
}

/// What the SQL rule reads of one file's literals.
struct SqlScan {
    /// A literal reads `family_member` or a held relative's labels.
    reads_relatives: bool,
    /// The names this file's queries give the relations that hold relatives' labels: a fragment
    /// counts with a query only when it filters one of them ([`filters_alias`]).
    aliases: Aliases,
    /// A filter on the label columns of [`Self::aliases`].
    filter: LabelFilter,
    /// The filters on relatives' labels, as (line, the filter).
    filters: Vec<(usize, String)>,
    /// The literals that name `family_member` and its labels in SQL the parser cannot read.
    unreadable: Vec<(usize, String)>,
    /// The literals that name no relation, with the public function or constant that holds them: a
    /// fragment of a query some other file may build ([`violations`]).
    fragments: Vec<(usize, String, Option<String>)>,
}

fn sql_scan(literals: &[Literal]) -> SqlScan {
    let (table, held, relation) = (names_family_member(), reads_held_member_labels(), names_relation());
    let normal = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let reads_relatives = literals.iter().any(|l| table.is_match(&l.sql) || held.is_match(&l.sql));
    // every query on `family_member` is read whole, by the parser
    let readings: Vec<Option<Reading>> = literals
        .iter()
        .map(|l| table.is_match(&l.sql).then(|| read_sql(&l.sql, true)))
        .collect();
    let mut aliases = Aliases::default();
    for (l, reading) in literals.iter().zip(&readings) {
        match reading {
            Some(r) if r.parsed => aliases.merge(r.aliases.clone()),
            Some(_) if relation.is_match(&l.sql) => aliases.unknown = true,
            _ => {}
        }
    }
    let filter = aliases.filter();
    let (mut filters, mut unreadable, mut fragments) = (Vec::new(), Vec::new(), Vec::new());
    for (l, reading) in literals.iter().zip(&readings) {
        let fragment = !relation.is_match(&l.sql);
        // a held relative's labels are read through `oh_held_is_sensitive` only (#328 review round 5)
        let direct = reading.as_ref().is_some_and(|r| r.filters) || held.is_match(&l.sql);
        // a fragment counts with this file's relative queries when it filters a relation they read
        // (#328 review round 14: an observation filter beside a gated relative query is not one)
        let with_queries = fragment && reads_relatives && filter.matches(&l.sql) && filters_alias(&l.sql, &aliases);
        let cannot = reading
            .as_ref()
            .is_some_and(|r| r.unreadable || (!r.parsed && names_labels().is_match(&l.sql)));
        if direct || with_queries {
            filters.push((l.line, normal(&l.sql)));
        } else if cannot {
            unreadable.push((l.line, normal(&l.sql)));
        } else if fragment && l.owner.is_some() {
            fragments.push((l.line, normal(&l.sql), l.owner.clone()));
        }
    }
    SqlScan {
        reads_relatives,
        aliases,
        filter,
        filters,
        unreadable,
        fragments,
    }
}

/// The literals of `text` that filter a relative on its labels, by line: a query on `family_member`
/// with a label filter; any read of a held relative's labels (`'member'->'sensitivity'`); a filter
/// fragment (a literal that names no relation) in a file whose queries read relatives, whichever
/// function holds it (#328 review round 5: a helper's literal, not only the query's own function's);
/// or a query on `family_member` and its labels the parser cannot read.
fn sql_label_filters(text: &str) -> Vec<(usize, String)> {
    let mut literals = Vec::new();
    string_literals(&parse(text, "a probe"), None, &mut literals);
    let scan = sql_scan(&literals);
    scan.filters.into_iter().chain(scan.unreadable).collect()
}

/// The names `sql` gives the relations that hold relatives' labels.
fn relative_aliases(sql: &str) -> BTreeSet<String> {
    read_sql(sql, true).aliases.into_keys().collect()
}

/// Parse a PostgreSQL dollar-quote opening tag (`$$` or `$tag$`) starting at `bytes[i] == b'$'`.
fn dollar_tag(bytes: &[u8], i: usize) -> Option<&[u8]> {
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    let mut j = i + 1;
    if bytes.get(j) == Some(&b'$') {
        return Some(&bytes[i..=j]);
    }
    if bytes.get(j).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
        j += 1;
        while bytes.get(j).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            j += 1;
        }
        if bytes.get(j) == Some(&b'$') {
            return Some(&bytes[i..=j]);
        }
    }
    None
}

/// The statements of a migration, splitting at PostgreSQL `;` statement boundaries while preserving
/// semicolons and `--` inside single/double-quoted strings and dollar-quoted bodies (`$$` and `$tag$`).
fn statements(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while i < bytes.len() {
        // Line comment outside quotes
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment outside quotes
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            current.push(' ');
            continue;
        }
        // Single-quoted string literal ('' escape)
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if bytes.get(i) == Some(&b'\'') {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            current.push_str(&sql[start..i]);
            continue;
        }
        // Double-quoted identifier ("" escape)
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    if bytes.get(i) == Some(&b'"') {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            current.push_str(&sql[start..i]);
            continue;
        }
        // Dollar-quoted string ($$ or $tag$)
        if bytes[i] == b'$'
            && let Some(tag) = dollar_tag(bytes, i)
        {
            let start = i;
            i += tag.len();
            while i < bytes.len() {
                if bytes[i..].starts_with(tag) {
                    i += tag.len();
                    break;
                }
                i += 1;
            }
            current.push_str(&sql[start..i]);
            continue;
        }
        // Statement terminator
        if bytes[i] == b';' {
            if !current.trim().is_empty() {
                out.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().expect("valid utf-8");
        current.push(ch);
        i += ch.len_utf8();
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// The text inside the parentheses that open at the start of `rest`, or None.
fn parenthesised(rest: &str) -> Option<&str> {
    let rest = rest.trim_start();
    if !rest.starts_with('(') {
        return None;
    }
    let mut depth = 0usize;
    for (i, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// A function's identity as PostgreSQL keys it: its input argument types, the name, mode and default
/// of each dropped (`(doc uuid, out n int)` and `(uuid)` are both `(uuid)`). Each type is its whole
/// text (#328 review round 14: `time without time zone` and `timestamp without time zone` are two
/// types), its parameter name dropped: a first word is a name when a second word follows that does
/// not go on a type (`precision`, `with`, `without`, `varying`), so `x double precision` and
/// `double precision` agree.
fn signature(args: &str) -> String {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for c in args.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    parts.push(current);
    let types: Vec<String> = parts
        .iter()
        .filter_map(|arg| {
            let arg = arg.to_lowercase();
            let arg = arg.split(" default ").next().unwrap_or_default();
            let arg = arg.split('=').next().unwrap_or_default();
            let mut words: Vec<&str> = arg.split_whitespace().collect();
            match words.first() {
                Some(&"out") => return None,
                Some(&("in" | "inout" | "variadic")) => {
                    words.remove(0);
                }
                _ => {}
            }
            const GOES_ON: &[&str] = &["precision", "with", "without", "varying"];
            if words.len() > 1 && !GOES_ON.contains(&words[1]) {
                words.remove(0);
            }
            (!words.is_empty()).then(|| canonical_pg_type(&words.join(" ")))
        })
        .collect();
    format!("({})", types.join(", "))
}

/// Canonicalize equivalent PostgreSQL built-in type aliases so `int` and `int4` (etc.) produce the
/// same function signature key across CREATE, CREATE OR REPLACE, and DROP statements.
fn canonical_pg_type(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    let mut arrays = 0usize;
    loop {
        if let Some(rest) = s.strip_suffix("[]") {
            arrays += 1;
            s = rest.trim_end().to_string();
        } else if let Some(rest) = s.strip_suffix(" array") {
            arrays += 1;
            s = rest.trim_end().to_string();
        } else {
            break;
        }
    }
    let base = s.strip_prefix("pg_catalog.").unwrap_or(&s);
    let canon = match base {
        "int" | "int4" | "integer" => "integer",
        "int2" | "smallint" => "smallint",
        "int8" | "bigint" => "bigint",
        "bool" | "boolean" => "boolean",
        "float4" | "real" => "real",
        "float8" | "double precision" => "double precision",
        "decimal" | "numeric" => "numeric",
        "varchar" | "character varying" => "character varying",
        "char" | "character" => "character",
        "timestamptz" | "timestamp with time zone" => "timestamp with time zone",
        "timestamp" | "timestamp without time zone" => "timestamp without time zone",
        "timetz" | "time with time zone" => "time with time zone",
        "time" | "time without time zone" => "time without time zone",
        other => other,
    };
    let mut out = canon.to_string();
    if arrays > 0 {
        // PostgreSQL treats `integer[]` and `integer[][]` as the same array type (§8.15.1).
        out.push_str("[]");
    }
    out
}

/// Split a comma-separated list of DROP targets on top-level commas (outside parentheses).
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}

/// The views and functions the database holds after `migrations` (file name, SQL) run in order: each
/// one's last `create`, unless a later `drop` removed it, as (file, key, definition). A function's key
/// is its name and its input types ([`signature`], #328 review round 5), so an overload is a function
/// of its own: replacing or dropping one leaves the others. A `drop function` with no argument list
/// drops the one function of that name; with several overloads live, PostgreSQL refuses it as
/// ambiguous, so it removes nothing and is reported (#328 review round 15).
fn live_definitions(migrations: &[(String, String)]) -> (Vec<(String, String, String)>, Vec<String>) {
    let create = Regex::new(r"(?is)^\s*create\s+(?:or\s+replace\s+)?(?:materialized\s+)?(view|function)\s+([\w.]+)")
        .expect("create pattern");
    let drop = Regex::new(r"(?is)^\s*drop\s+(?:materialized\s+)?(view|function)\s+(?:if\s+exists\s+)?(.+)")
        .expect("drop pattern");
    let drop_target = Regex::new(r"(?is)^([\w.]+)").expect("drop target pattern");
    let key = |kind: &str, name: &str, args: Option<&str>| {
        let (kind, name) = (kind.to_lowercase(), name.to_lowercase());
        match (kind.as_str(), args) {
            ("function", Some(args)) => format!("function {name}{}", signature(args)),
            _ => format!("{kind} {name}"),
        }
    };
    let mut live: Vec<(String, String, String)> = Vec::new();
    let mut ambiguous = Vec::new();
    for (file, sql) in migrations {
        for statement in statements(sql) {
            if let Some(c) = create.captures(&statement) {
                let rest = &statement[c.get(0).map_or(0, |m| m.end())..];
                let k = key(&c[1], &c[2], parenthesised(rest));
                live.retain(|(_, l, _)| *l != k);
                live.push((file.clone(), k, statement.clone()));
            } else if let Some(d) = drop.captures(&statement) {
                let kind = &d[1];
                let targets = d[2].trim();
                for target in split_top_level_commas(targets) {
                    let Some(m) = drop_target.captures(target) else {
                        continue;
                    };
                    let name = &m[1];
                    let rest = &target[m.get(0).map_or(0, |x| x.end())..];
                    let args = parenthesised(rest);
                    let k = key(kind, name, args);
                    if kind.eq_ignore_ascii_case("function") && args.is_none() {
                        let prefix = format!("{k}(");
                        let overloads = live.iter().filter(|(_, l, _)| l.starts_with(&prefix)).count();
                        if overloads > 1 {
                            ambiguous.push(format!(
                                "{file}: drop {k} names {overloads} overloads; give its argument types"
                            ));
                            continue;
                        }
                        live.retain(|(_, l, _)| !l.starts_with(&prefix));
                    } else {
                        live.retain(|(_, l, _)| *l != k);
                    }
                }
            }
        }
    }
    (live, ambiguous)
}

/// The live definitions that filter relatives on their labels, as `file: view|function key`: one that
/// reads `family_member` and filters on labels, unless it is the rule itself ([`SQL_RULE`]); any that
/// reads a held relative's labels; and one that names `family_member` and its labels in SQL the
/// parser cannot read. Each is judged on what it reads, never excused by a mention of the restriction
/// elsewhere in its body (#328 review round 5: `oh_document_is_sensitive` calls
/// `oh_held_is_sensitive`, which once excused a bare label filter beside it).
fn migration_label_filters(migrations: &[(String, String)]) -> Vec<String> {
    let (table, held) = (names_family_member(), reads_held_member_labels());
    let (live, ambiguous) = live_definitions(migrations);
    live.into_iter()
        .filter_map(|(file, key, def)| {
            let reading = (key != SQL_RULE && table.is_match(&def)).then(|| read_sql(&def, false));
            if reading.as_ref().is_some_and(|r| r.filters) || held.is_match(&def) {
                Some(format!(
                    "{file}: {key} filters relatives on their labels without the restriction"
                ))
            } else if reading.is_some_and(|r| r.unreadable || (!r.parsed && names_labels().is_match(&def))) {
                Some(format!(
                    "{file}: {key} names family_member and its labels in SQL the parser cannot read; write it whole"
                ))
            } else {
                None
            }
        })
        .chain(ambiguous)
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

/// The identifiers of `nodes`, at any depth.
/// The names `nodes` reaches another item by: a call (`name(`), a path (`module::name`), or a
/// constant (an upper-case name). A local variable that shares a helper's name is none of these.
fn identifiers(nodes: &[Node], out: &mut BTreeSet<String>) {
    for (i, n) in nodes.iter().enumerate() {
        match n {
            Node::Ident(name, _) => {
                let called = matches!(nodes.get(i + 1), Some(Node::Group(Delimiter::Parenthesis, ..)));
                let pathed = i > 0 && nodes[i - 1].is_punct(':');
                let constant =
                    name.chars().any(|c| c.is_ascii_uppercase()) && !name.chars().any(|c| c.is_ascii_lowercase());
                if called || pathed || constant {
                    out.insert(name.clone());
                }
            }
            Node::Group(_, inner, _) => identifiers(inner, out),
            _ => {}
        }
    }
}

/// The 1-based line numbers in `src` where `marker` appears inside an actual Rust comment
/// (`// ...` or `/* ... */`), lexed with full-file context so comment-like text inside multiline
/// regular or raw string literals is never treated as a comment.
fn comment_marker_lines(src: &str, marker: &str) -> BTreeSet<usize> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut line = 1usize;
    let mut marked = BTreeSet::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                let start = i + 2;
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                if src[start..i].contains(marker) {
                    marked.insert(line);
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let start = i + 2;
                let start_line = line;
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                let end = if depth == 0 { i - 2 } else { bytes.len() };
                for (offset, part) in src[start..end].split('\n').enumerate() {
                    if part.contains(marker) {
                        marked.insert(start_line + offset);
                    }
                }
            }
            b'\'' => {
                // Skip character/byte literals (like `'"'`) without mis-parsing lifetimes (`'a`).
                if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
                        if bytes[j] == b'\\' {
                            j += 2;
                        } else {
                            j += 1;
                        }
                    }
                    if j < bytes.len() && bytes[j] == b'\'' {
                        i = j + 1;
                    } else {
                        i += 1;
                    }
                } else if let Some(ch) = src[i + 1..].chars().next() {
                    let next = i + 1 + ch.len_utf8();
                    if ch != '\n' && next < bytes.len() && bytes[next] == b'\'' {
                        i = next + 1;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                            line += 1;
                        }
                        i += 2;
                    } else if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'r' if i + 1 < bytes.len() && (bytes[i + 1] == b'"' || bytes[i + 1] == b'#') => {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    i = j + 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\n' {
                            line += 1;
                            i += 1;
                        } else if bytes[i] == b'"'
                            && i + hashes < bytes.len()
                            && bytes[i + 1..=i + hashes].iter().all(|&b| b == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    marked
}

/// The ungated reads in `files`, as `path:line: text`.
fn violations(files: &[PathBuf]) -> Vec<String> {
    let root = crates();
    let relatives = names_relatives();
    let mut found = Vec::new();
    // per file: its path, whether its queries read relatives, its identifiers, its fragments
    let mut scans = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let family_module = rel == "ownhealth-core/src/family.rs" || rel.starts_with("ownhealth-core/src/family/");
        let text = std::fs::read_to_string(path).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        let at = |line: usize| lines.get(line.wrapping_sub(1)).copied().unwrap_or_default().trim();
        let marker_lines = comment_marker_lines(&text, LABELS_OK);
        let marked = |line: usize| line > 1 && marker_lines.contains(&(line - 1));
        let tokens = parse(&text, &rel);
        let about_relatives = family_module || relatives.is_match(&text);
        if !family_module {
            for line in ungated_calls(&tokens) {
                found.push(format!("{rel}:{line}: {}", at(line)));
            }
            for (line, path) in ungated_imports(&tokens) {
                found.push(format!("{rel}:{line}: imports the ungated read {path}: {}", at(line)));
            }
        }
        let mut checks = Vec::new();
        label_checks(&tokens, &mut checks);
        for (line, member, statement) in checks {
            if (about_relatives || member) && !marked(line) && !marked(statement) {
                found.push(format!("{rel}:{line}: {}", at(line)));
            }
        }
        let mut literals = Vec::new();
        string_literals(&tokens, None, &mut literals);
        let scan = sql_scan(&literals);
        for (line, sql) in &scan.filters {
            found.push(format!("{rel}:{line}: filters relatives on their labels: {sql}"));
        }
        for (line, sql) in &scan.unreadable {
            found.push(format!(
                "{rel}:{line}: names family_member and its labels in SQL the parser cannot read; write it whole: {sql}"
            ));
        }
        let mut names = BTreeSet::new();
        identifiers(&tokens, &mut names);
        scans.push((rel, scan, names));
    }
    found.sort_by_key(|f| {
        let mut parts = f.splitn(3, ':');
        let file = parts.next().unwrap_or_default().to_string();
        let line: usize = parts.next().and_then(|l| l.parse().ok()).unwrap_or_default();
        (file, line)
    });
    // a fragment a helper or a constant holds counts with the queries of every file that names it
    for (rel, scan, _) in &scans {
        for (line, sql, owner) in &scan.fragments {
            let Some(owner) = owner else { continue };
            if let Some((user, _, _)) = scans.iter().find(|(other, s, names)| {
                other != rel
                    && s.reads_relatives
                    && names.contains(owner)
                    && s.filter.matches(sql)
                    && filters_alias(sql, &s.aliases)
            }) {
                found.push(format!(
                    "{rel}:{line}: filters relatives on their labels through {owner} in {user}: {sql}"
                ));
            }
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

/// Writes probe files under a fresh directory and scans them.
fn scan_probe(name: &str, files: &[(&str, &str)]) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("family-gate-{name}-{}", std::process::id()));
    let src = dir.join("ownhealth-probe").join("src");
    std::fs::create_dir_all(&src).expect("probe dir");
    let paths: Vec<PathBuf> = files
        .iter()
        .map(|(file, text)| {
            let path = src.join(file);
            std::fs::write(&path, text).expect("probe file");
            path
        })
        .collect();
    let found = violations(&paths);
    std::fs::remove_dir_all(&dir).ok();
    found
}

/// The line numbers of `found`.
fn lines_of(found: &[String]) -> Vec<&str> {
    found.iter().filter_map(|f| f.split(':').nth(1)).collect()
}

/// The scan itself catches an ungated read and a bare label check: a check that cannot fail is
/// not a check.
#[test]
fn the_scan_catches_an_ungated_read() {
    let found = scan_probe(
        "ungated",
        &[(
            "family_probe.rs",
            "fn a() { family::get(&mut c, id); }\nfn b(m: &Member) -> bool { m.sensitivity.is_empty() }\n\
             // gate: labels\nfn c(m: &MemberIn) -> bool { m.sensitivity.is_empty() }\n\
             #[cfg(test)]\nfn d() { family::get(&mut c, id); }\n",
        )],
    );
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found[0].ends_with(":1: fn a() { family::get(&mut c, id); }"),
        "{found:?}"
    );
    assert!(found[1].contains(":2: "), "{found:?}");
}

/// The label rule covers every file that deals with relatives, whatever its name, and every shape of
/// a label check: a raw resource's labels and a held payload's (#328 review round 4: the review list,
/// in `review_shown.rs`, checked a held relative's labels alone). A statement that names the
/// restriction, or is marked, passes; a file about something else is not read.
#[test]
fn the_scan_catches_a_label_check_in_any_file_about_relatives() {
    let found = scan_probe(
        "labels",
        &[
            (
                "review_shown.rs",
                "// a held \"member\" payload\n\
                 fn a(r: &Value) -> bool { !mapping::sensitivity(r).is_empty() }\n\
                 fn b(held: &Map) -> bool { truthy(held.get(\"sensitivity\")) }\n\
                 fn c(m: &Value) -> bool { m.sensitivity.is_empty() }\n\
                 fn d(r: &Value) -> bool { mapping::is_sensitive(r) }\n\
                 fn e(held: &Map) -> bool { truthy(held.get(\"sensitivity\")) || truthy(held.get(\"restricted\")) }\n\
                 // gate: labels\nfn f(o: &Map) -> bool { truthy(o.get(\"sensitivity\")) }\n",
            ),
            (
                "observations.rs",
                "fn g(o: &Obs) -> bool { o.sensitivity.is_empty() }\n",
            ),
        ],
    );
    assert_eq!(lines_of(&found), ["2", "3", "4"], "{found:#?}");
}

/// #328 review round 5: Rust is read as tokens. A `//` inside a string is not a comment, so a label
/// check after a URL on the same line counts; a check split over lines, an index by `"sensitivity"`
/// and a `.len()` count are checks too; and only the item under `#[cfg(test)]` is skipped, not the
/// production code after it. A doc comment that quotes a check is not code.
#[test]
fn the_scan_reads_rust_as_tokens() {
    let found = scan_probe(
        "tokens",
        &[(
            "family_tokens.rs",
            "fn a(m: &Member) -> bool { let u = \"https://example.org\"; m.sensitivity.is_empty() }\n\
             fn b(m: &Member) -> bool {\n    m.sensitivity\n        .is_empty()\n}\n\
             fn c(held: &Value) -> bool { truthy(&held[\"sensitivity\"]) }\n\
             fn d(m: &Member) -> bool { m.sensitivity.len() > 0 }\n\
             #[cfg(test)]\nfn helper() -> bool { true }\n\
             fn e(m: &Member) -> bool { m.sensitivity.is_empty() }\n\
             /// `m.sensitivity.is_empty()` in a doc comment is not code\n\
             fn f(m: &Member) -> bool { m.sensitivity.is_empty() || m.restricted }\n",
        )],
    );
    assert_eq!(lines_of(&found), ["1", "3", "6", "7", "10"], "{found:#?}");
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
        // #328 review round 5: and with it, read directly beside the predicate
        r#""select 1 from review_item r where oh_held_is_sensitive(r.payload->'record') \
           or r.payload->'member'->'sensitivity' <> '[]'""#,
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
        /// "select id from family_member where sensitivity = '{}'" in a doc comment is not SQL
        fn x() {}
    "#;
    assert!(sql_label_filters(passes).is_empty(), "{:#?}", sql_label_filters(passes));
}

/// A filter kept apart from its query counts with it (#328 review rounds 4 and 5): a `format!`
/// fragment in the same function, a `const` at the top level, a helper function's literal in the same
/// file, and a helper in another file whose function a relative query names. The same fragment beside
/// a query on another table passes.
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
    let helper = r#"
        fn hide_labels() -> &'static str { "m.sensitivity = '{}'" }
        fn list() -> String {
            format!("select m.id from family_member m where {}", hide_labels())
        }
    "#;
    assert_eq!(sql_label_filters(helper).len(), 1, "a helper's fragment");
    let other = r#"
        fn list() -> String {
            let filter = "o.sensitivity = '{}'";
            format!("select o.id from observation o where {filter}")
        }
        fn relatives() -> &'static str { "select id from family_member_access" }
    "#;
    assert!(sql_label_filters(other).is_empty(), "{:#?}", sql_label_filters(other));
    // a helper in another file
    let found = scan_probe(
        "helper",
        &[
            (
                "sql_parts.rs",
                "pub fn hide_labels() -> &'static str { \"m.sensitivity = '{}'\" }\n",
            ),
            (
                "family_list.rs",
                "fn list() -> String {\n    format!(\"select m.id from family_member m where {}\", sql_parts::hide_labels())\n}\n",
            ),
            (
                "observation_list.rs",
                "pub fn visible() -> &'static str { \"o.sensitivity = '{}'\" }\n\
                 fn list() -> String { format!(\"select o.id from observation o where {}\", visible()) }\n",
            ),
            // controls: a private helper reaches no other file, even one that calls its own helper of
            // that name, and a variable that shares a public helper's name does not call it
            (
                "clinical.rs",
                "fn live(a: &str) -> String { format!(\"cardinality({a}.sensitivity) = 0\") }\n\
                 fn rows() -> String { format!(\"select o.id from observation o where {}\", live(\"o\")) }\n",
            ),
            (
                "clinical_parts.rs",
                "pub fn shown(a: &str) -> String { format!(\"cardinality({a}.sensitivity) = 0\") }\n",
            ),
            (
                "relatives.rs",
                "fn live() -> bool { true }\n\
                 fn read(shown: bool) -> &'static str {\n    let _ = (live(), shown);\n    \"select m.id from family_member m\"\n}\n",
            ),
        ],
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].contains("sql_parts.rs:1:") && found[0].contains("through hide_labels"),
        "{found:#?}"
    );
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

/// #328 review round 5: a function is its name and its argument types. A gated overload beside an
/// ungated one leaves the ungated one live, and dropping one overload leaves the other; a drop with
/// no argument list drops them all.
#[test]
fn the_scan_keys_a_live_function_by_its_signature() {
    let migrations = |files: &[(&str, &str)]| -> Vec<(String, String)> {
        files
            .iter()
            .map(|(f, s)| ((*f).to_string(), (*s).to_string()))
            .collect()
    };
    let ungated = "create function held(doc uuid) returns boolean language sql as $$\n  \
                   select exists (select 1 from review_item r where r.document_id = doc\n    \
                   and jsonb_array_length(r.payload->'member'->'sensitivity') > 0)\n$$;\n";
    let gated = "create function held(key text) returns boolean language sql as $$\n  \
                 select exists (select 1 from review_item r where r.id::text = key\n    \
                 and oh_held_is_sensitive(r.payload->'member'))\n$$;\n";
    let found = migration_label_filters(&migrations(&[("1.sql", ungated), ("2.sql", gated)]));
    assert_eq!(found.len(), 1, "an overload replaced the ungated one: {found:#?}");
    assert!(found[0].contains("function held(uuid)"), "{found:#?}");
    // dropping the other overload leaves it; dropping it by its own signature removes it
    let found = migration_label_filters(&migrations(&[
        ("1.sql", ungated),
        ("2.sql", gated),
        ("3.sql", "drop function held(text);\n"),
    ]));
    assert_eq!(found.len(), 1, "{found:#?}");
    let found = migration_label_filters(&migrations(&[
        ("1.sql", ungated),
        ("2.sql", gated),
        ("3.sql", "drop function held(uuid);\n"),
    ]));
    assert!(found.is_empty(), "{found:#?}");
    // with no argument list, a drop removes the one function of the name; beside an overload,
    // PostgreSQL refuses it as ambiguous, so it removes nothing and is reported (#328 review round
    // 15)
    let found = migration_label_filters(&migrations(&[
        ("1.sql", ungated),
        ("2.sql", "drop function if exists held;\n"),
    ]));
    assert!(found.is_empty(), "the one function of the name: {found:#?}");
    let found = migration_label_filters(&migrations(&[
        ("1.sql", ungated),
        ("2.sql", gated),
        ("3.sql", "drop function if exists held;\n"),
    ]));
    assert_eq!(
        found.len(),
        2,
        "the ambiguous drop and the ungated overload it left: {found:#?}"
    );
    assert!(found.iter().any(|f| f.contains("names 2 overloads")), "{found:#?}");
    assert!(
        found.iter().any(|f| f.contains("function held(uuid) filters")),
        "{found:#?}"
    );
    // multiword types are whole types: a gated `timestamp without time zone` overload never stands
    // for an ungated `time without time zone` one (#328 review round 14)
    let at_time = ungated.replace("held(doc uuid)", "held(at time without time zone)");
    let at_timestamp = gated.replace("held(key text)", "held(at timestamp without time zone)");
    let found = migration_label_filters(&migrations(&[("1.sql", &at_time), ("2.sql", &at_timestamp)]));
    assert_eq!(
        found.len(),
        1,
        "a multiword overload replaced the ungated one: {found:#?}"
    );
    assert!(found[0].contains("function held(time without time zone)"), "{found:#?}");
    let named = at_timestamp
        .replace("held(at timestamp without time zone)", "held(time without time zone)")
        .replace("create function", "create or replace function");
    let found = migration_label_filters(&migrations(&[("1.sql", &at_time), ("2.sql", &named)]));
    assert!(
        found.is_empty(),
        "the same multiword type, named or not, replaces it: {found:#?}"
    );
    // the same signature, written with a parameter name, replaces it
    let replaced = gated
        .replace("held(key text)", "held(uuid)")
        .replace("create function", "create or replace function");
    let found = migration_label_filters(&migrations(&[("1.sql", ungated), ("2.sql", &replaced)]));
    assert!(found.is_empty(), "{found:#?}");
}

/// #328 review round 5 (Gemini 6): a definition is judged on each read, never excused because the
/// restriction shows up somewhere else in it. A function that calls `oh_held_is_sensitive` for one
/// payload and filters a held relative's labels directly beside it fails, and so does a view on
/// `family_member` that names `restricted` but filters on labels; the rule's own view passes.
#[test]
fn the_scan_judges_each_read_of_a_live_definition() {
    let migrations = |files: &[(&str, &str)]| -> Vec<(String, String)> {
        files
            .iter()
            .map(|(f, s)| ((*f).to_string(), (*s).to_string()))
            .collect()
    };
    let beside = "create function doc_sensitive(doc uuid) returns boolean language sql as $$\n  \
                  select exists (select 1 from review_item r where r.document_id = doc and (\n    \
                  oh_held_is_sensitive(r.payload->'record')\n    \
                  or jsonb_array_length(r.payload->'member'->'sensitivity') > 0))\n$$;\n";
    let named =
        "create view w as select m.id, m.restricted from family_member m where cardinality(m.sensitivity) = 0;\n";
    let rule = "create view family_member_access as select m.id, \
                cardinality(m.sensitivity) > 0 or m.restricted as sensitive from family_member m;\n";
    let found = migration_label_filters(&migrations(&[("1.sql", beside), ("2.sql", named), ("3.sql", rule)]));
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(found.iter().all(|f| !f.contains("family_member_access")), "{found:#?}");
}

/// #328 review round 14: a restriction excuses a label check only when it is the same value's. A
/// check on one value beside another value's restriction fails; the value's own restriction, or a
/// rule given that value, passes.
#[test]
fn the_scan_ties_a_restriction_to_the_value_it_checks() {
    let found = scan_probe(
        "own-restriction",
        &[(
            "family_restriction.rs",
            "fn a(member: &Member, other: &Obs) -> bool { member.sensitivity.is_empty() || other.restricted }\n\
             fn b(member: &Member) -> bool { member.sensitivity.is_empty() || member.restricted }\n\
             fn c(held: &Map, r: &Value) -> bool { truthy(held.get(\"sensitivity\")) || mapping::is_sensitive(r) }\n\
             fn d(held: &Map) -> bool { truthy(held.get(\"sensitivity\")) || held_sensitive(held) }\n\
             fn e(r: &Value, o: &Value) -> bool { mapping::sensitivity(r).is_empty() && !family::restricted(o) }\n\
             fn f(r: &Value) -> bool { mapping::sensitivity(r).is_empty() && !family::restricted(r) }\n",
        )],
    );
    assert_eq!(lines_of(&found), ["1", "3", "5"], "{found:#?}");
}

/// #328 review round 14: an ungated read imported under its own name, or under another, is a read
/// the call rule cannot see by its path; the import itself fails outside the family module. A glob
/// of a module that holds one fails too; importing the gate, or the module itself, passes.
#[test]
fn the_scan_catches_an_ungated_read_imported_by_name() {
    let found = scan_probe(
        "imports",
        &[(
            "relatives_import.rs",
            "use ownhealth_core::family::get as get_relative;\n\
             use ownhealth_core::family::{self, gate, shared::{current}};\n\
             use ownhealth_core::family::shared::*;\n\
             use ownhealth_core::family::gate as relatives;\n\
             fn a() { get_relative(&mut c, id); }\n",
        )],
    );
    assert_eq!(lines_of(&found), ["1", "2", "3"], "{found:#?}");
}

/// #328 review round 14: a label filter counts with a file's relative queries only when it filters
/// the table they read. An observation filter beside a gated relative query passes; the same filter
/// on the relative's alias fails.
#[test]
fn the_scan_ties_a_filter_fragment_to_the_table_it_filters() {
    let beside = r#"
        fn relatives() -> &'static str {
            "select m.id, 'from family_member o' from family_member m join family_member_access a on a.id = m.id where not a.sensitive"
        }
        fn labs() -> String {
            let filter = "o.sensitivity = '{}'";
            format!("select o.id from observation o where {filter}")
        }
    "#;
    assert!(sql_label_filters(beside).is_empty(), "{:#?}", sql_label_filters(beside));
    let on_relatives = beside.replace("o.sensitivity", "m.sensitivity");
    assert_eq!(sql_label_filters(&on_relatives).len(), 1, "the relative's alias");
    let bare = beside.replace("o.sensitivity", "sensitivity");
    assert_eq!(
        sql_label_filters(&bare).len(),
        1,
        "an unqualified filter may be the relative's"
    );
}

/// #328 review round 15: in a complete query, and in a live view's or function's body, each label
/// filter belongs to the relation its qualifier names. A query that gates relatives and filters the
/// observations it joins passes; the same filter on the relative's alias, an unqualified one, and
/// one on an alias the block does not name fail.
#[test]
fn the_scan_ties_a_filter_in_a_complete_query_to_the_relation_it_filters() {
    let gated = "select m.id, o.id from family_member m join family_member_access a on a.id = m.id \
                 join observation o on o.profile_id = m.profile_id where not a.sensitive and FILTER";
    let cases = [
        ("cardinality(o.sensitivity) = 0", false),
        ("cardinality(coalesce(o.sensitivity, '{}')) = 0", false),
        ("o.sensitivity = '{}'", false),
        ("cardinality(m.sensitivity) = 0", true),
        ("cardinality(coalesce(m.sensitivity, '{}')) = 0", true),
        ("m.sensitivity = '{}'", true),
        ("cardinality(sensitivity) = 0", true),
        ("cardinality(x.sensitivity) = 0", true),
        ("cardinality(family_member.sensitivity) = 0", true),
        ("cardinality(observation.sensitivity) = 0", true),
    ];
    let mut wrong = Vec::new();
    for (filter, fails) in cases {
        let query = gated.replace("FILTER", filter);
        let literal = format!("let _ = \"{query}\";\n");
        if sql_label_filters(&literal).is_empty() == fails {
            wrong.push(format!("query, {filter}: want fails {fails}"));
        }
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        if found.is_empty() == fails {
            wrong.push(format!("view, {filter}: want fails {fails}: {found:#?}"));
        }
    }
    // An unaliased table keeps its physical name in scope (both Rust SQL scan and migrations).
    let unaliased_obs = "select m.id, observation.id from family_member m join family_member_access a on a.id = m.id \
                         join observation on observation.profile_id = m.profile_id where not a.sensitive and cardinality(observation.sensitivity) = 0";
    assert!(
        sql_label_filters(&format!("let _ = \"{unaliased_obs}\";\n")).is_empty(),
        "unaliased JOIN observation must allow observation.sensitivity"
    );
    assert!(
        migration_label_filters(&[("1.sql".to_string(), format!("create view v as {unaliased_obs};\n"))]).is_empty(),
        "unaliased JOIN observation in view must allow observation.sensitivity"
    );
    // Without an explicit alias on family_member, JOIN must not be consumed as its alias.
    let unaliased = "select family_member.id, o.id from family_member join family_member_access a on a.id = family_member.id \
                     join observation o on o.profile_id = family_member.profile_id where not a.sensitive and cardinality(o.sensitivity) = 0";
    assert!(
        sql_label_filters(&format!("let _ = \"{unaliased}\";\n")).is_empty(),
        "FROM family_member JOIN observation o must record o"
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_scan_resolves_family_module_aliases_and_pg_statement_boundaries() {
    let aliased = r#"
        use ownhealth_core::family as relatives;
        use ownhealth_core::family::gate as fgate;
        fn ok(c: &mut PgConnection, p: &Permission, id: Uuid) {
            let _ = fgate::relative(c, p, id, Cutoff::Current);
        }
        fn bad(c: &mut PgConnection, id: Uuid) {
            let _ = relatives::get(c, id);
        }
    "#;
    let calls = ungated_calls(&parse(aliased, "alias probe"));
    assert_eq!(calls.len(), 1, "expected relatives::get to be caught, got {calls:?}");

    // Tagged dollar quotes ($body$) and quoted '--' must preserve statement boundaries.
    for tag in ["$$", "$body$"] {
        let sql = format!(
            "create function f() returns boolean language plpgsql as {tag}\n\
             declare x text := 'keep--dash;here';\n\
             begin\n\
               perform 1;\n\
               return exists (select 1 from family_member m where cardinality(coalesce(m.sensitivity, '{{}}')) = 0);\n\
             end;\n\
             {tag};\n"
        );
        let found = migration_label_filters(&[("1.sql".to_string(), sql)]);
        assert_eq!(
            found.len(),
            1,
            "tag {tag} should catch filter after internal semicolon: {found:#?}"
        );
    }
}

#[test]
fn the_scan_handles_quoted_sensitivity_shared_aliases_pg_types_multi_drop_and_comment_markers() {
    // 1. Quoted "sensitivity" identifier in SQL comparisons (both Rust SQL scan and migrations).
    let gated = "select m.id, o.id from family_member m join family_member_access a on a.id = m.id \
                 join observation o on o.profile_id = m.profile_id where not a.sensitive and FILTER";
    for (filter, fails) in [
        ("m.\"sensitivity\" = '{}'", true),
        ("m.sensitivity = '{}'", true),
        ("o.\"sensitivity\" = '{}'", false),
    ] {
        let query = gated.replace("FILTER", filter);
        let literal = format!("let _ = {:?};\n", query);
        assert_eq!(
            !sql_label_filters(&literal).is_empty(),
            fails,
            "rust SQL scan for {filter}"
        );
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        assert_eq!(!found.is_empty(), fails, "migration scan for {filter}: {found:#?}");
    }

    // 2. Aliases of ownhealth_core::family::shared are caught while family::gate stays permitted.
    let shared_alias = r#"
        use ownhealth_core::family::shared as fshared;
        use ownhealth_core::family::gate as fgate;
        fn ok(c: &mut PgConnection, p: &Permission, id: Uuid) {
            let _ = fgate::relative(c, p, id, Cutoff::Current);
        }
        fn bad(c: &mut PgConnection, ids: &[Uuid]) {
            let _ = fshared::current(c, ids);
        }
    "#;
    let calls = ungated_calls(&parse(shared_alias, "shared alias probe"));
    assert_eq!(calls.len(), 1, "expected fshared::current to be caught, got {calls:?}");

    // 3. Canonical PostgreSQL type aliases (int/int4) match across CREATE, CREATE OR REPLACE, DROP
    //    while distinct overloads stay separate.
    let pg_types = vec![
        (
            "1.sql".to_string(),
            "create function held(int) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n\
             create function held(text) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n"
                .to_string(),
        ),
        (
            "2.sql".to_string(),
            "create or replace function held(int4) returns boolean language sql as $$ select true $$;\n".to_string(),
        ),
    ];
    let remaining = migration_label_filters(&pg_types);
    assert_eq!(
        remaining.len(),
        1,
        "replacing held(int) via held(int4) must leave only held(text): {remaining:#?}"
    );
    assert!(
        remaining[0].contains("held(text)"),
        "expected held(text) to remain after int4 replacement, got {remaining:#?}"
    );
    let dropped_int4 = vec![
        (
            "1.sql".to_string(),
            "create function held(int) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n"
                .to_string(),
        ),
        ("2.sql".to_string(), "drop function held(int4);\n".to_string()),
    ];
    assert!(
        migration_label_filters(&dropped_int4).is_empty(),
        "drop function held(int4) must remove held(int)"
    );

    // 4. Multi-object DROP FUNCTION and DROP VIEW process every named object.
    let multi_drop_fn = vec![
        (
            "1.sql".to_string(),
            "create function helper() returns void language sql as $$ select 1 $$;\n\
             create function held(uuid) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n"
                .to_string(),
        ),
        (
            "2.sql".to_string(),
            "drop function if exists helper(), held(uuid) cascade;\n".to_string(),
        ),
    ];
    assert!(
        migration_label_filters(&multi_drop_fn).is_empty(),
        "multi-object DROP FUNCTION must remove held(uuid)"
    );
    let multi_drop_view = vec![
        (
            "1.sql".to_string(),
            "create view v_ok as select 1;\n\
             create view v_bad as select id from family_member m where m.sensitivity = '{}';\n"
                .to_string(),
        ),
        (
            "2.sql".to_string(),
            "drop view if exists v_ok, v_bad cascade;\n".to_string(),
        ),
    ];
    assert!(
        migration_label_filters(&multi_drop_view).is_empty(),
        "multi-object DROP VIEW must remove v_bad"
    );

    // 1b. Quoted relation aliases (`observation AS "o"` + `"o"."sensitivity"`) are recognized in
    //     both Rust SQL and migration scans while quoted relative aliases remain rejected.
    let quoted_alias_sql = "select \"m\".id, \"o\".id from family_member as \"m\" \
                            join family_member_access a on a.id = \"m\".id \
                            join observation as \"o\" on \"o\".profile_id = \"m\".profile_id \
                            where not a.sensitive and FILTER";
    for (filter, fails) in [
        ("\"o\".\"sensitivity\" = '{}'", false),
        ("\"m\".\"sensitivity\" = '{}'", true),
    ] {
        let query = quoted_alias_sql.replace("FILTER", filter);
        let literal = format!("let _ = {:?};\n", query);
        assert_eq!(
            !sql_label_filters(&literal).is_empty(),
            fails,
            "rust SQL scan for quoted alias {filter}"
        );
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        assert_eq!(
            !found.is_empty(),
            fails,
            "migration scan for quoted alias {filter}: {found:#?}"
        );
    }

    // 1c. Query-block alias scoping: an inner subquery's alias shadows an outer one without leaking
    //     outward, while an unshadowed outer `family_member` alias still applies inside nested blocks.
    let scoped_cases = [
        (
            "inner observation shadows outer family_member alias m",
            "SELECT m.id \
             FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             WHERE NOT a.sensitive \
               AND EXISTS ( \
                 SELECT 1 FROM observation m \
                 WHERE cardinality(m.sensitivity) = 0 \
               )",
            false,
        ),
        (
            "inner family_member alias m filtering sensitivity is still rejected",
            "SELECT m.id \
             FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             WHERE NOT a.sensitive \
               AND EXISTS ( \
                 SELECT 1 FROM family_member m \
                 WHERE cardinality(m.sensitivity) = 0 \
               )",
            true,
        ),
        (
            "correlated inner subquery referencing outer family_member alias m is rejected",
            "SELECT m.id \
             FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             WHERE NOT a.sensitive \
               AND EXISTS ( \
                 SELECT 1 FROM observation o \
                 WHERE cardinality(m.sensitivity) = 0 \
               )",
            true,
        ),
        (
            "inner observation alias m does not leak to outer family_member filter",
            "SELECT m.id \
             FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             WHERE NOT a.sensitive \
               AND EXISTS ( \
                 SELECT 1 FROM observation m \
                 WHERE m.profile_id = a.profile_id \
               ) \
               AND cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "derived table alias r on family_member stays unbound and is rejected",
            "SELECT r.id \
             FROM (SELECT * FROM family_member WHERE status = 'current') r \
             WHERE cardinality(r.sensitivity) = 0",
            true,
        ),
        (
            "parenthesised join binds inner family_member alias m over outer observation alias m",
            "SELECT 1 \
             FROM observation m \
             WHERE EXISTS ( \
               SELECT 1 FROM (family_member m JOIN family_member_access a ON a.id = m.id) \
               WHERE cardinality(m.sensitivity) = 0 \
             )",
            true,
        ),
        (
            "UNION sibling branch does not inherit observation alias m from earlier branch",
            "SELECT 1 FROM observation m \
             UNION ALL \
             SELECT 1 FROM family_member x WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "UNION sibling branch on observation m is not poisoned by earlier family_member alias m",
            "SELECT m.id FROM family_member m JOIN family_member_access a ON a.id = m.id WHERE NOT a.sensitive \
             UNION ALL \
             SELECT m.id FROM observation m WHERE cardinality(m.sensitivity) = 0",
            false,
        ),
        (
            "comma-listed family_member alias m shadows outer observation alias m",
            "SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM review_item r, family_member m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "FROM ONLY family_member alias m shadows outer observation alias m",
            "SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM ONLY family_member m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "FROM ONLY (family_member) AS m shadows outer observation alias m",
            "SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM ONLY (family_member) AS m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "quoted observation alias \"family_member\" is not rebound to family_member",
            "SELECT f.id \
             FROM family_member f \
             JOIN family_member_access a ON a.id = f.id \
             JOIN observation AS \"family_member\" ON \"family_member\".profile_id = f.profile_id \
             WHERE NOT a.sensitive AND cardinality(\"family_member\".sensitivity) = 0",
            false,
        ),
        (
            "correlated outer observation AS \"family_member\" is not shadowed by inner aliased family_member f",
            "SELECT 1 \
             FROM observation AS \"family_member\" \
             WHERE EXISTS ( \
               SELECT 1 FROM family_member f \
               JOIN family_member_access a ON a.id = f.id \
               WHERE NOT a.sensitive AND cardinality(\"family_member\".sensitivity) = 0 \
             )",
            false,
        ),
        (
            "JOIN \"observation\" o is recognized as observation and passes",
            "SELECT m.id, o.id \
             FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             JOIN \"observation\" o ON o.profile_id = m.profile_id \
             WHERE NOT a.sensitive AND cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "top-level quoted \"family_member\" m is flagged",
            "SELECT m.id FROM \"family_member\" m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "subquery quoted public.\"family_member\" m shadows outer observation m and is flagged",
            "SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM public.\"family_member\" m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "string literal 'family_member o' does not bind outer observation alias o to family_member",
            "SELECT 1 FROM observation o \
             WHERE EXISTS ( \
               SELECT 'family_member o' FROM family_member f \
               JOIN family_member_access a ON a.id = f.id \
               WHERE NOT a.sensitive AND cardinality(o.sensitivity) = 0 \
             )",
            false,
        ),
        (
            "comma-listed quoted \"family_member\" alias m shadows outer observation alias m",
            "SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM review_item r, \"family_member\" m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "CTE wrapping family_member is flagged when filtered on sensitivity",
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM fm m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "CTE wrapping family_member shadows outer observation alias m",
            "SELECT 1 FROM observation m \
             WHERE EXISTS ( \
               WITH fm AS (SELECT * FROM family_member) \
               SELECT 1 FROM fm m WHERE cardinality(m.sensitivity) = 0 \
             )",
            true,
        ),
        (
            "chained CTE wrapping family_member is flagged",
            "WITH fm AS (SELECT * FROM family_member), fm2 AS (SELECT * FROM fm) \
             SELECT 1 FROM fm2 m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "comma-listed CTE wrapping family_member shadows outer observation alias m",
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM observation m \
             WHERE EXISTS (SELECT 1 FROM review_item r, fm m WHERE cardinality(m.sensitivity) = 0)",
            true,
        ),
        (
            "quoted CTE name wrapping family_member is flagged",
            "WITH \"fm\" AS MATERIALIZED (SELECT * FROM family_member) \
             SELECT 1 FROM \"fm\" m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "CTE not reading family_member passes when joined beside gated family_member",
            "WITH obs AS (SELECT * FROM observation) \
             SELECT m.id FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             JOIN obs o ON o.profile_id = m.profile_id \
             WHERE NOT a.sensitive AND cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "quoted CTE name with dot wrapping family_member is flagged",
            "WITH \"f.m\" AS (SELECT * FROM family_member) \
             SELECT 1 FROM \"f.m\" m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "non-recursive sibling CTE sees outer relative CTE before local shadowing",
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM observation m \
             WHERE EXISTS ( \
               WITH x AS (SELECT * FROM fm), fm AS (SELECT * FROM observation) \
               SELECT 1 FROM x m WHERE cardinality(m.sensitivity) = 0 \
             )",
            true,
        ),
        (
            "nested CTE shadowing outer relative CTE with observation passes",
            "WITH fm AS (SELECT * FROM family_member), \
             obs AS (WITH fm AS (SELECT * FROM observation) SELECT * FROM fm) \
             SELECT 1 FROM obs o WHERE cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "multibyte UTF-8 quoted alias before FROM family_member does not panic and is flagged",
            "SELECT 1 AS \"é\" FROM family_member m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
    ];
    let mut wrong_scoped = Vec::new();
    for (desc, query, fails) in scoped_cases {
        let literal = format!("let _ = {:?};\n", query);
        let rust_failed = !sql_label_filters(&literal).is_empty();
        if rust_failed != fails {
            wrong_scoped.push(format!("rust SQL scan: {desc} (got {rust_failed}, want {fails})"));
        }
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        let mig_failed = !found.is_empty();
        if mig_failed != fails {
            wrong_scoped.push(format!(
                "migration scan: {desc} (got {mig_failed}, want {fails}): {found:#?}"
            ));
        }
    }
    assert!(wrong_scoped.is_empty(), "{wrong_scoped:#?}");

    // `INSERT INTO family_member AS m` and `DELETE/MERGE ... USING family_member m` bind alias `m`.
    assert!(
        relative_aliases("INSERT INTO family_member AS m (id) VALUES ($1)").contains("m"),
        "INSERT INTO family_member AS m must bind alias m"
    );
    assert!(
        relative_aliases("DELETE FROM review_item USING family_member m WHERE cardinality(m.sensitivity) = 0")
            .contains("m"),
        "DELETE ... USING family_member m must bind alias m"
    );
    assert!(
        !sql_label_filters(
            "let _ = \"INSERT INTO family_member AS m (id) VALUES ($1) ON CONFLICT (id) DO UPDATE SET notes = 'x' WHERE cardinality(m.sensitivity) = 0\";\n"
        )
        .is_empty(),
        "INSERT INTO family_member AS m label filter must be caught"
    );
    assert!(
        !sql_label_filters(
            "let _ = \"DELETE FROM review_item USING family_member m WHERE cardinality(m.sensitivity) = 0\";\n"
        )
        .is_empty(),
        "DELETE ... USING family_member m label filter must be caught"
    );

    // 3b. Array dimensions collapse to one `[]` suffix (PostgreSQL treats `integer[][]` and
    //     `integer[]` as the same type) while keeping scalar `integer` distinct.
    let array_dims = vec![
        (
            "1.sql".to_string(),
            "create function held(integer[][]) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n\
             create function held(integer) returns boolean language sql as $$ select exists (select 1 from family_member m where m.sensitivity = '{}') $$;\n"
                .to_string(),
        ),
        ("2.sql".to_string(), "drop function held(integer[]);\n".to_string()),
    ];
    let array_remaining = migration_label_filters(&array_dims);
    assert_eq!(
        array_remaining.len(),
        1,
        "dropping held(integer[]) must drop held(integer[][]) while keeping scalar held(integer): {array_remaining:#?}"
    );
    assert!(
        array_remaining[0].contains("held(integer)"),
        "expected scalar held(integer) to remain after array drop, got {array_remaining:#?}"
    );

    // 5. `gate: labels` is only accepted inside an actual comment (with full-file lexical context),
    //    never inside a single-line or multiline string literal.
    assert!(comment_marker_lines(r#"let note = "gate: labels";"#, LABELS_OK).is_empty());
    assert!(comment_marker_lines(r##"let note = r#"gate: labels"#;"##, LABELS_OK).is_empty());
    assert!(
        comment_marker_lines(
            "let note = \"first line\n// gate: labels\";\nlet _ = member.sensitivity.is_empty();\n",
            LABELS_OK
        )
        .is_empty(),
        "comment-like text inside a multiline string must not mark its line"
    );
    assert!(comment_marker_lines("// gate: labels, UI badge only", LABELS_OK).contains(&1));
    assert!(comment_marker_lines("let x = 1; /* gate: labels */", LABELS_OK).contains(&1));
}

#[test]
fn the_scan_ignores_relation_keywords_inside_quoted_identifiers() {
    let cases = [
        (
            "quoted projection alias \"using family_member o\" does not bind o",
            "SELECT 1 FROM observation o \
             WHERE EXISTS ( \
               SELECT 1 AS \"using family_member o\" FROM family_member f \
               JOIN family_member_access a ON a.id = f.id \
               WHERE NOT a.sensitive AND cardinality(o.sensitivity) = 0 \
             )",
            false,
        ),
        (
            "FROM \"family_member\" AS m still binds m and is flagged",
            "SELECT m.id FROM \"family_member\" AS m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
    ];
    for (desc, query, fails) in cases {
        let literal = format!("let _ = {:?};\n", query);
        assert_eq!(!sql_label_filters(&literal).is_empty(), fails, "rust SQL scan: {desc}");
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        assert_eq!(!found.is_empty(), fails, "migration scan: {desc}: {found:#?}");
    }
}

#[test]
fn the_scan_keeps_dots_inside_quoted_relation_names() {
    let cases = [
        (
            "unaliased CTE \"x.m\" keeps its dot and does not overwrite family_member AS m",
            "WITH \"x.m\" AS (SELECT 1) \
             SELECT m.id FROM family_member AS m \
             JOIN \"x.m\" ON true \
             WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "unaliased public.observation still registers observation",
            "SELECT m.id FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             JOIN public.observation ON observation.profile_id = m.profile_id \
             WHERE NOT a.sensitive AND cardinality(observation.sensitivity) = 0",
            false,
        ),
    ];
    for (desc, query, fails) in cases {
        let literal = format!("let _ = {:?};\n", query);
        assert_eq!(!sql_label_filters(&literal).is_empty(), fails, "rust SQL scan: {desc}");
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        assert_eq!(!found.is_empty(), fails, "migration scan: {desc}: {found:#?}");
    }
}

#[test]
fn the_scan_handles_cte_scope_table_bodies_subqueries_and_unicode_idents() {
    let cases = [
        (
            "non-ASCII unquoted CTE identifier wrapping family_member is flagged",
            "WITH fmé AS (SELECT * FROM family_member) \
             SELECT 1 FROM fmé m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "local non-relative CTE named family_member shadows base table",
            "WITH family_member AS (SELECT * FROM observation), \
             obs AS (SELECT * FROM family_member) \
             SELECT 1 FROM obs o WHERE cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "schema-qualified public.family_member still flags despite local family_member CTE",
            "WITH family_member AS (SELECT * FROM observation), \
             rel AS (SELECT * FROM public.family_member) \
             SELECT 1 FROM rel r WHERE cardinality(r.sensitivity) = 0",
            true,
        ),
        (
            "scalar subquery inside COALESCE in CTE body is flagged",
            "WITH x AS (SELECT COALESCE((SELECT sensitivity FROM family_member LIMIT 1), '{}') AS sensitivity) \
             SELECT 1 FROM x WHERE cardinality(x.sensitivity) = 0",
            true,
        ),
        (
            "TABLE CTE body referencing a relative CTE is flagged",
            "WITH fm AS (SELECT * FROM family_member), fm2 AS (TABLE fm) \
             SELECT 1 FROM fm2 m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "comma in ORDER BY does not classify observation CTE as relative",
            "WITH fm AS (SELECT * FROM family_member), \
             obs AS (SELECT o.*, 1 AS fm FROM observation o ORDER BY o.id, fm) \
             SELECT 1 FROM obs o WHERE cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "earlier non-recursive CTE does not see later sibling shadowing observation",
            "WITH x AS (SELECT * FROM observation o WHERE cardinality(o.sensitivity) = 0), \
             observation AS (SELECT * FROM family_member) \
             SELECT * FROM x",
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (desc, query, fails) in cases {
        let literal = format!("let _ = {:?};\n", query);
        let rust_failed = !sql_label_filters(&literal).is_empty();
        if rust_failed != fails {
            wrong.push(format!("rust SQL scan: {desc} (got {rust_failed}, want {fails})"));
        }
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        let mig_failed = !found.is_empty();
        if mig_failed != fails {
            wrong.push(format!(
                "migration scan: {desc} (got {mig_failed}, want {fails}): {found:#?}"
            ));
        }
    }
    let shadowed_fragment = r#"
        fn list() -> String {
            let filter = "o.sensitivity = '{}'";
            let _ = filter;
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT (WITH fm AS (SELECT * FROM observation) SELECT 1 FROM fm o)"
                .to_string()
        }
    "#;
    if !sql_label_filters(shadowed_fragment).is_empty() {
        wrong.push(format!(
            "fragment alias collection: inner shadowed fm should not bind o: {:#?}",
            sql_label_filters(shadowed_fragment)
        ));
    }
    let outer_fragment = r#"
        fn list() -> String {
            let filter = "o.sensitivity = '{}'";
            let _ = filter;
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT (SELECT 1 FROM fm o)"
                .to_string()
        }
    "#;
    if sql_label_filters(outer_fragment).is_empty() {
        wrong.push("fragment alias collection: unshadowed outer fm should bind o".to_string());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_scan_handles_statement_boundaries_is_distinct_from_and_comma_nonrelative_aliases() {
    let mut wrong = Vec::new();
    let multi_stmt = "WITH family_member AS (SELECT 1) SELECT count(*) FROM family_member; \
                      SELECT count(*) FROM family_member m WHERE cardinality(m.sensitivity) = 0;";
    let rust_multi = format!("let _ = {:?};\n", multi_stmt);
    if sql_label_filters(&rust_multi).is_empty() {
        wrong.push("rust SQL scan: CTE shadowing family_member must reset at semicolon".to_string());
    }
    let fn_multi = format!("create function check_rel() returns bigint language sql as $$\n  {multi_stmt}\n$$;\n");
    if migration_label_filters(&[("1.sql".to_string(), fn_multi)]).is_empty() {
        wrong.push("migration scan: CTE shadowing family_member must reset at semicolon".to_string());
    }

    let cases = [
        (
            "IS DISTINCT FROM does not treat comparison operand as a relative CTE read",
            "WITH fm AS (SELECT * FROM family_member), \
             obs AS (SELECT o.* FROM observation o CROSS JOIN (VALUES (1)) AS t(fm) WHERE 0 IS DISTINCT FROM fm) \
             SELECT 1 FROM obs o WHERE cardinality(o.sensitivity) = 0",
            false,
        ),
        (
            "comma-listed nonrelative CTE alias shadows outer family_member alias",
            "WITH obs AS (SELECT * FROM observation) \
             SELECT 1 FROM family_member m \
             JOIN family_member_access a ON a.id = m.id \
             WHERE NOT a.sensitive \
               AND EXISTS (SELECT 1 FROM review_item r, obs m WHERE cardinality(m.sensitivity) = 0)",
            false,
        ),
    ];
    for (desc, query, fails) in cases {
        let literal = format!("let _ = {:?};\n", query);
        let rust_failed = !sql_label_filters(&literal).is_empty();
        if rust_failed != fails {
            wrong.push(format!("rust SQL scan: {desc} (got {rust_failed}, want {fails})"));
        }
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        let mig_failed = !found.is_empty();
        if mig_failed != fails {
            wrong.push(format!(
                "migration scan: {desc} (got {mig_failed}, want {fails}): {found:#?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Each case through both readers, the Rust literals' and the migrations' (as a view): the cases whose
/// verdict is not the one expected, each with what it got.
fn wrong_verdicts(cases: &[(&str, &str, bool)]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (desc, query, fails) in cases {
        let reading = read_sql(query, true);
        if !reading.parsed || reading.unreadable || reading.filters != *fails {
            wrong.push(format!(
                "parser: {desc} (want filters {fails}): parsed {}, unreadable {}, filters {}",
                reading.parsed, reading.unreadable, reading.filters
            ));
        }
        let literal = format!("let _ = {query:?};\n");
        let found = sql_label_filters(&literal);
        if found.is_empty() == *fails {
            wrong.push(format!("rust SQL scan: {desc} (want fails {fails}): {found:#?}"));
        }
        let view = format!("create view v as {query};\n");
        let found = migration_label_filters(&[("1.sql".to_string(), view)]);
        if found.is_empty() == *fails {
            wrong.push(format!("migration scan: {desc} (want fails {fails}): {found:#?}"));
        }
    }
    wrong
}

/// #393, shape 1: a label column keeps its labels under another name, through a CTE's column list, a
/// projection's alias, a derived table's column list or a function of it. A renamed column that is
/// not the labels passes. A fragment that filters the new name beside the query that gives it fails.
#[test]
fn the_parser_follows_a_label_column_under_another_name() {
    let cases = [
        (
            "CTE column list renames sensitivity",
            "WITH fm(s) AS (SELECT sensitivity FROM family_member) SELECT 1 FROM fm m WHERE cardinality(m.s) = 0",
            true,
        ),
        (
            "projection alias renames sensitivity",
            "WITH fm AS (SELECT m.sensitivity AS s FROM family_member m) SELECT 1 FROM fm WHERE fm.s = '{}'",
            true,
        ),
        (
            "derived table column list renames a renamed column",
            "SELECT 1 FROM (SELECT m.sensitivity AS s FROM family_member m) x(t) WHERE cardinality(x.t) = 0",
            true,
        ),
        (
            "a function of the labels carries them",
            "WITH fm AS (SELECT coalesce(sensitivity, '{}') AS s FROM family_member) \
             SELECT 1 FROM fm WHERE array_length(fm.s, 1) IS NULL",
            true,
        ),
        (
            "a column list over a star renames every column",
            "WITH fm(a, b, c) AS (SELECT * FROM family_member) SELECT 1 FROM fm WHERE cardinality(fm.c) = 0",
            true,
        ),
        (
            "renamed column that is not the labels",
            "WITH fm(s) AS (SELECT status FROM family_member) SELECT 1 FROM fm m WHERE cardinality(m.s) = 0",
            false,
        ),
        (
            "renamed labels of another table",
            "WITH o(s) AS (SELECT sensitivity FROM observation) \
             SELECT m.id FROM family_member m JOIN family_member_access a ON a.id = m.id \
             JOIN o ON true WHERE NOT a.sensitive AND cardinality(o.s) = 0",
            false,
        ),
    ];
    let mut wrong = wrong_verdicts(&cases);
    let fragment = r#"
        fn list() -> String {
            let hide = "cardinality(fm.s) = 0";
            format!("WITH fm(s) AS (SELECT sensitivity FROM family_member) SELECT 1 FROM fm WHERE {hide}")
        }
    "#;
    if sql_label_filters(fragment).len() != 1 {
        wrong.push(format!(
            "fragment on a renamed column: {:#?}",
            sql_label_filters(fragment)
        ));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #393, shape 2: a dollar-quoted string is a string. A `WITH` inside one binds nothing outside it,
/// in either direction. A string that holds a whole label filter is read as the SQL it is.
#[test]
fn the_parser_reads_a_dollar_quoted_string_as_a_string() {
    let cases = [
        (
            "a WITH in a dollar-quoted string does not rebind fm",
            "WITH fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM fm m WHERE cardinality(m.sensitivity) = 0 \
             UNION ALL SELECT $$ WITH fm AS (SELECT * FROM observation) SELECT 1 $$::int",
            true,
        ),
        (
            "a relative CTE in a dollar-quoted string does not bind fm",
            "WITH fm AS (SELECT * FROM observation) \
             SELECT $$ WITH fm AS (SELECT * FROM family_member) SELECT 1 $$ FROM fm m WHERE cardinality(m.sensitivity) = 0",
            false,
        ),
        (
            "a string that holds a label filter",
            "SELECT $q$SELECT 1 FROM family_member m WHERE cardinality(m.sensitivity) = 0$q$",
            true,
        ),
    ];
    let wrong = wrong_verdicts(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #393, shape 3: `SEARCH` and `CYCLE` on a recursive CTE end nothing: the CTEs after them are bound,
/// and the columns they carry keep their labels.
#[test]
fn the_parser_reads_search_and_cycle_clauses() {
    let cases = [
        (
            "a relative CTE after SEARCH",
            "WITH RECURSIVE t(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM t WHERE id < 3) \
             SEARCH DEPTH FIRST BY id SET ord, \
             fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM fm m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "a relative CTE after CYCLE",
            "WITH RECURSIVE t(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM t WHERE id < 3) \
             CYCLE id SET is_cycle USING path, \
             fm AS (SELECT * FROM family_member) \
             SELECT 1 FROM fm m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "labels carried through a recursive CTE with CYCLE",
            "WITH RECURSIVE t(id, s) AS (SELECT id, sensitivity FROM family_member \
             UNION ALL SELECT t.id, t.s FROM t WHERE false) CYCLE id SET c USING p \
             SELECT 1 FROM t WHERE cardinality(t.s) = 0",
            true,
        ),
        (
            "an observation CTE after SEARCH",
            "WITH RECURSIVE t(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM t WHERE id < 3) \
             SEARCH BREADTH FIRST BY id SET ord, \
             fm AS (SELECT * FROM observation) \
             SELECT 1 FROM fm m JOIN family_member f ON true WHERE cardinality(m.sensitivity) = 0",
            false,
        ),
    ];
    let wrong = wrong_verdicts(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #393, shape 4: `WITH RECURSIVE` nested deep is read once per level, not once per pass of every
/// level around it, and still finds the relative at the bottom. (The parse tree itself stops near ten
/// such levels; deeper SQL cannot be read, so it fails as SQL the parser cannot read.)
#[test]
fn the_parser_reads_deeply_nested_recursive_ctes_once() {
    let nested = |bottom: &str| {
        let mut sql = format!("SELECT * FROM {bottom}");
        for i in 0..8 {
            sql = format!(
                "WITH RECURSIVE r{i} AS (SELECT * FROM ({sql}) s{i} UNION ALL SELECT * FROM r{i} WHERE false) \
                 SELECT * FROM r{i}"
            );
        }
        format!("SELECT 1 FROM ({sql}) m JOIN family_member f ON true WHERE cardinality(m.sensitivity) = 0")
    };
    let started = std::time::Instant::now();
    let relative = nested("family_member");
    let other = nested("observation");
    let wrong = wrong_verdicts(&[
        ("relative at the bottom", relative.as_str(), true),
        ("observation at the bottom", other.as_str(), false),
    ]);
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "nested recursive CTEs took {:?}",
        started.elapsed()
    );
}

/// #393, shapes 5, 6 and 7: a `$` in an alias is part of the name; an unquoted non-ASCII name folds
/// its ASCII letters only, as PostgreSQL folds it in a UTF-8 database (`Ém` and `ém` are two CTEs); and
/// a quoted CTE name that ends in `.family_member` is a CTE, not the relative table.
#[test]
fn the_parser_reads_dollar_aliases_non_ascii_names_and_dotted_cte_names() {
    let cases = [
        (
            "an alias with $ before family_member",
            "SELECT 1 FROM review_item r$where, \"family_member\" m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "an alias with $ on family_member, the filter on observation",
            "SELECT 1 FROM family_member r$where JOIN family_member_access a ON a.id = r$where.id, observation m \
             WHERE NOT a.sensitive AND cardinality(m.sensitivity) = 0",
            false,
        ),
        (
            "Ém is the relative CTE",
            "WITH Ém AS (SELECT * FROM family_member), ém AS (SELECT * FROM observation) \
             SELECT 1 FROM Ém m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
        (
            "ém is the observation CTE",
            "WITH Ém AS (SELECT * FROM family_member), ém AS (SELECT * FROM observation) \
             SELECT 1 FROM ém m WHERE cardinality(m.sensitivity) = 0",
            false,
        ),
        (
            "a quoted CTE named x.family_member over observation",
            "WITH \"x.family_member\" AS (SELECT * FROM observation) \
             SELECT 1 FROM \"x.family_member\" m WHERE cardinality(m.sensitivity) = 0",
            false,
        ),
        (
            "a quoted CTE named x.family_member over family_member",
            "WITH \"x.family_member\" AS (SELECT * FROM family_member) \
             SELECT 1 FROM \"x.family_member\" m WHERE cardinality(m.sensitivity) = 0",
            true,
        ),
    ];
    let wrong = wrong_verdicts(&cases);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// SQL on `family_member` and its labels that the parser cannot read fails rather than passes: in a
/// Rust literal, and in a live function whose language the scan does not read. A literal that names
/// the table but not its labels is not SQL the rule needs.
#[test]
fn sql_on_labels_the_parser_cannot_read_fails() {
    let found = sql_label_filters(
        "let _ = \"select id from family_member m where cardinality(m.sensitivity) = 0 and\";\n\
         let _ = \"no family_member row for this profile\";\n",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, 1, "{found:#?}");
    let perl = "create function held(doc uuid) returns boolean language plperl as $$\n  \
                return spi_exec_query('select 1 from family_member m where cardinality(m.sensitivity) = 0');\n$$;\n";
    let found = migration_label_filters(&[("1.sql".to_string(), perl.to_string())]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("cannot read"), "{found:#?}");
    // PL/pgSQL is read statement by statement, a trigger's row as a relation it cannot name
    let trigger = "create function guard() returns trigger language plpgsql as $$\n\
                   begin\n  if cardinality(new.sensitivity) = 0 and exists (select 1 from family_member) then\n    \
                   return new;\n  end if;\n  return null;\nend;\n$$;\n";
    let found = migration_label_filters(&[("1.sql".to_string(), trigger.to_string())]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("filters relatives"), "{found:#?}");
    // #458: a trigger's row in parentheses is the same row
    let found = migration_label_filters(&[(
        "1.sql".to_string(),
        trigger.replace("new.sensitivity", "(new).sensitivity"),
    )]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("filters relatives"), "{found:#?}");
    // #458: SQL built from constant strings is read joined; with a part that is not a constant it
    // cannot be read. No single part names both the table and its labels.
    let dynamic = |sql: &str| {
        format!(
            "create function run(filter text) returns void language plpgsql as $$\n\
             begin\n  execute {sql};\nend;\n$$;\n"
        )
    };
    let joined = dynamic("'select id from family_member ' || 'where cardinality(sensitivity) = 0'");
    let found = migration_label_filters(&[("1.sql".to_string(), joined)]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("filters relatives"), "{found:#?}");
    let cast = dynamic("'select id from family_member '::text || 'where ' || 'sensitivity = ''{}'''");
    let found = migration_label_filters(&[("1.sql".to_string(), cast)]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("filters relatives"), "{found:#?}");
    let open = dynamic("'select id from family_member where ' || filter || ' and cardinality(sensitivity) = 0'");
    let found = migration_label_filters(&[("1.sql".to_string(), open)]);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("cannot read"), "{found:#?}");
    // a joined string that does not filter on the labels, and one that never names them, pass
    for sql in [
        "'select id from family_member ' || 'where sensitivity is not null'",
        "'select id from family_member where ' || filter",
    ] {
        let found = migration_label_filters(&[("1.sql".to_string(), dynamic(sql))]);
        assert!(found.is_empty(), "{sql}: {found:#?}");
    }
}

/// The whole scan can go red: a violating file beside the real crates, and a violating migration after
/// the real ones, each go through the entry points the real scan uses and are reported, while the real
/// tree alone reports nothing of either.
#[test]
fn the_real_scan_reports_a_seeded_violation() {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates()).expect("crates").flatten() {
        rust_files(&entry.path().join("src"), &mut files);
    }
    let dir = std::env::temp_dir().join(format!("family-gate-seeded-{}", std::process::id()));
    let src = dir.join("ownhealth-seeded").join("src");
    std::fs::create_dir_all(&src).expect("seeded dir");
    let seeded = src.join("seeded.rs");
    std::fs::write(
        &seeded,
        "pub fn hidden() -> &'static str {\n    \
         \"WITH fm(s) AS (SELECT sensitivity FROM family_member) SELECT m.id FROM fm m WHERE cardinality(m.s) = 0\"\n}\n",
    )
    .expect("seeded file");
    files.push(seeded);
    let found = violations(&files);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].contains("seeded.rs:2: filters relatives on their labels"),
        "{found:#?}"
    );
    let mut migrations = migrations();
    migrations.push((
        "9999_seeded.sql".to_string(),
        "create view seeded as select m.id from family_member m where m.sensitivity = '{}';\n".to_string(),
    ));
    let found = migration_label_filters(&migrations);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].starts_with("9999_seeded.sql: view seeded"), "{found:#?}");
}
