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
//! - SQL that reads `family_member` and filters on a `sensitivity` column (`= '{}'`, `<> '{}'`,
//!   `cardinality(...)`, `array_length(...)`): the rule in SQL is `family_member_access.sensitive`,
//!   which joins the labels, the restriction and a shared relative's inputs (#305 review round 6);
//! - SQL that reads a held relative's labels (`'member'->'sensitivity'`) at all: the rule is
//!   `oh_held_is_sensitive`, which reads the payload it is given.
//!
//! Rust is read as tokens (#328 review round 5), with the lexer the compiler's macros use
//! (`proc-macro2`): comments are gone, a `//` inside a string is a string, a check split over lines is
//! one check, a doc comment is not SQL, and only the items under `#[cfg(test)]` are skipped, wherever
//! they sit. A string literal is read as the program sees it, escapes and line continuations decoded.
//! A filter kept apart from its query (a `format!` fragment, a `const`, a helper's literal) counts with
//! every query of its file, and with the queries of any file that names the function or constant that
//! holds it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex::Regex;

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

/// A filter on a `sensitivity` column or key: compared with the empty array (`'{}'`, or `'{{}}'` in
/// a `format!` string), or counted with `cardinality`, `array_length` or `jsonb_array_length`
/// (including nested argument expressions such as `cardinality(coalesce(m.sensitivity, '{}'))`).
fn sensitivity_filter_spans(sql: &str) -> Vec<(usize, usize)> {
    use std::sync::OnceLock;
    static EQ: OnceLock<Regex> = OnceLock::new();
    static COUNT_CALL: OnceLock<Regex> = OnceLock::new();
    static LABEL: OnceLock<Regex> = OnceLock::new();
    let eq =
        EQ.get_or_init(|| Regex::new(r#"(?i)\bsensitivity['"]?\s*(?:=|<>|!=)\s*'\{\{?\}\}?'"#).expect("eq pattern"));
    let count_call = COUNT_CALL.get_or_init(|| {
        Regex::new(r"(?i)\b(?:cardinality|array_length|jsonb_array_length)\s*\(").expect("count pattern")
    });
    let label = LABEL.get_or_init(|| Regex::new(r"(?i)\bsensitivity\b").expect("label pattern"));
    let mut spans: Vec<(usize, usize)> = eq.find_iter(sql).map(|m| (m.start(), m.end())).collect();
    for m in count_call.find_iter(sql) {
        let open = m.end() - 1;
        if let Some(inner) = parenthesised(&sql[open..]) {
            let close = open + 1 + inner.len() + 1;
            if label.is_match(inner) {
                spans.push((m.start(), close));
            }
        }
    }
    spans.sort_unstable();
    spans
}

fn has_sensitivity_filter(sql: &str) -> bool {
    !sensitivity_filter_spans(sql).is_empty()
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

/// What the SQL rule reads of one file's literals.
struct SqlScan {
    /// A literal reads `family_member` or a held relative's labels.
    reads_relatives: bool,
    /// The names this file's queries give the relative table (`family_member m` gives `m`, a bare
    /// `family_member` gives itself): a fragment counts with a query only when it filters one of
    /// them ([`filters_alias`]).
    aliases: BTreeSet<String>,
    /// The filters on relatives' labels, as (line, the filter).
    filters: Vec<(usize, String)>,
    /// The label filters that name no relation, with the function or constant that holds them: a
    /// fragment of a query some other file may build ([`violations`]).
    fragments: Vec<(usize, String, Option<String>)>,
}

/// Normalize a SQL identifier: unquoted identifiers fold to lowercase; double-quoted identifiers
/// preserve case and unescape `""` to `"`.
fn sql_ident(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.replace("\"\"", "\"")
    } else {
        raw.to_lowercase()
    }
}

fn sql_table_parts(raw: &str) -> Vec<String> {
    let part = Regex::new(r#""(?:""|[^"])+"|[\p{L}_][\w$]*"#).expect("table part pattern");
    part.find_iter(raw).map(|m| sql_ident(m.as_str())).collect()
}

/// Byte spans `(start, end)` of double-quoted identifiers in SQL whose comments and single-quoted
/// literals have already been masked with spaces.
fn double_quoted_spans(clean: &str) -> Vec<(usize, usize)> {
    let bytes = clean.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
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
            spans.push((start, i));
        } else {
            i += 1;
        }
    }
    spans
}

fn is_sql_clause_keyword(word: &str) -> bool {
    const NOT_ALIAS: &[&str] = &[
        "where",
        "join",
        "left",
        "right",
        "inner",
        "full",
        "cross",
        "on",
        "using",
        "group",
        "order",
        "limit",
        "union",
        "intersect",
        "except",
        "for",
        "set",
        "values",
        "returning",
        "natural",
        "and",
        "or",
        "having",
        "window",
        "offset",
    ];
    NOT_ALIAS.contains(&word)
}

/// Top-level `WITH [RECURSIVE] name [(cols)] AS [[NOT] MATERIALIZED] (body)` clauses in a query
/// block, returning `(is_recursive, vec![(normalized_name, body_start, body_end)])` in declaration
/// order.
type CteClause = (bool, Vec<(String, usize, usize)>);

fn cte_clauses(sql: &str) -> Vec<CteClause> {
    let clean = String::from_utf8(strip_sql_noise(sql)).expect("valid utf-8");
    let bytes = clean.as_bytes();
    let quoted = double_quoted_spans(&clean);
    let mut paren_end: BTreeMap<usize, usize> = BTreeMap::new();
    for (s, e) in sql_paren_spans(sql) {
        paren_end.insert(s - 1, e);
    }
    let skip_ws = |mut i: usize| -> usize {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let match_kw = |pos: usize, kw: &str| -> Option<usize> {
        let end = pos + kw.len();
        let slice = clean.get(pos..end)?;
        if !slice.eq_ignore_ascii_case(kw) {
            return None;
        }
        if clean[..pos].chars().next_back().is_some_and(is_ident_char) {
            return None;
        }
        if clean[end..].chars().next().is_some_and(is_ident_char) {
            return None;
        }
        Some(end)
    };
    let read_ident = |pos: usize| -> Option<(String, usize)> {
        let rest = clean.get(pos..)?;
        if rest.starts_with('"') {
            let mut i = pos + 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    if bytes.get(i) == Some(&b'"') {
                        i += 1;
                    } else {
                        return Some((sql_ident(&clean[pos..i]), i));
                    }
                } else {
                    i += 1;
                }
            }
            return None;
        }
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        if !(first.is_alphabetic() || first == '_') {
            return None;
        }
        let mut end = pos + first.len_utf8();
        for (off, ch) in chars {
            if is_ident_char(ch) {
                end = pos + off + ch.len_utf8();
            } else {
                break;
            }
        }
        Some((sql_ident(&clean[pos..end]), end))
    };

    let mut clauses = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(&close) = paren_end.get(&i) {
            i = close + 1;
            continue;
        }
        let step = clean[i..].chars().next().map_or(1, char::len_utf8);
        if quoted.iter().any(|&(qs, qe)| i >= qs && i < qe) {
            i += step;
            continue;
        }
        let Some(after_with) = match_kw(i, "with") else {
            i += step;
            continue;
        };
        let mut p = skip_ws(after_with);
        let is_recursive = if let Some(after_rec) = match_kw(p, "recursive") {
            p = skip_ws(after_rec);
            true
        } else {
            false
        };
        let mut defs = Vec::new();
        while let Some((name, after_name)) = read_ident(p) {
            p = skip_ws(after_name);
            if bytes.get(p) == Some(&b'(') {
                let Some(&close) = paren_end.get(&p) else {
                    break;
                };
                p = skip_ws(close + 1);
            }
            let Some(after_as) = match_kw(p, "as") else {
                break;
            };
            p = skip_ws(after_as);
            if let Some(after_not) = match_kw(p, "not") {
                p = skip_ws(after_not);
            }
            if let Some(after_mat) = match_kw(p, "materialized") {
                p = skip_ws(after_mat);
            }
            if bytes.get(p) != Some(&b'(') {
                break;
            }
            let Some(&close) = paren_end.get(&p) else {
                break;
            };
            defs.push((name, p + 1, close));
            p = skip_ws(close + 1);
            if bytes.get(p) == Some(&b',') {
                p = skip_ws(p + 1);
            } else {
                break;
            }
        }
        if !defs.is_empty() {
            clauses.push((is_recursive, defs));
        }
        i = p.max(after_with);
    }
    clauses
}

fn query_block_regex() -> Regex {
    Regex::new(r"(?i)\bselect\b|(?:^|[;)]|\b(?:union|intersect|except)(?:\s+(?:all|distinct))?\b)\s*table\b")
        .expect("query block pattern")
}

/// Whether `parts` (a parsed SQL table reference) resolves to the base `family_member` table or a
/// relative CTE in `ctes`, checking local CTE bindings before treating an unqualified name as the
/// base table.
fn resolves_to_family_member(parts: &[String], ctes: &BTreeMap<String, bool>) -> bool {
    if parts.len() == 1 {
        if let Some(&is_rel) = ctes.get(&parts[0]) {
            return is_rel;
        }
        return parts[0] == "family_member";
    }
    parts.last().is_some_and(|t| t == "family_member")
}

fn is_distinct_from(clean: &str, kw_start: usize) -> bool {
    let before = clean[..kw_start].trim_end();
    let bytes = before.as_bytes();
    if bytes.len() < 8 || !bytes[bytes.len() - 8..].eq_ignore_ascii_case(b"distinct") {
        return false;
    }
    before[..bytes.len() - 8]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'))
}

/// Top-level `;`-separated statement byte spans `(start, end)` in `sql`, ignoring semicolons inside
/// comments, quotes, or parentheses.
fn statement_spans(sql: &str) -> Vec<(usize, usize)> {
    let top = top_level_sql(sql);
    let quoted = double_quoted_spans(&top);
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (i, b) in top.bytes().enumerate() {
        if b == b';' && !quoted.iter().any(|&(qs, qe)| i >= qs && i < qe) {
            spans.push((start, i));
            start = i + 1;
        }
    }
    spans.push((start, sql.len()));
    spans
}

/// Top-level `FROM ...` / `USING ...` relation-list byte spans in `clean` (where comments and
/// single-quoted literals are already masked with spaces), stopping at the next clause keyword or
/// semicolon at paren depth 0.
fn from_using_clauses(clean: &str, quoted: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let start_pat = Regex::new(r"(?i)\b(?:from|using)\b").expect("from/using pattern");
    let stop_pat = Regex::new(
        r"(?i);|\b(?:where|group|having|window|order|limit|offset|fetch|for|union|intersect|except|set|values|returning|into)\b",
    )
    .expect("clause stop pattern");
    let bytes = clean.as_bytes();
    let mut depth_at = vec![0usize; bytes.len() + 1];
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        depth_at[i] = depth;
        if quoted.iter().any(|&(qs, qe)| i >= qs && i < qe) {
            continue;
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth = depth.saturating_sub(1);
        }
    }
    depth_at[bytes.len()] = depth;

    let mut out = Vec::new();
    for m in start_pat.find_iter(clean) {
        if depth_at[m.start()] != 0
            || quoted.iter().any(|&(qs, qe)| m.start() >= qs && m.start() < qe)
            || (m.as_str().eq_ignore_ascii_case("from") && is_distinct_from(clean, m.start()))
        {
            continue;
        }
        let tail = &clean[m.end()..];
        let mut end = clean.len();
        for s in stop_pat.find_iter(tail) {
            let abs = m.end() + s.start();
            if depth_at[abs] == 0 && !quoted.iter().any(|&(qs, qe)| abs >= qs && abs < qe) {
                end = abs;
                break;
            }
        }
        out.push((m.end(), end));
    }
    out
}

/// Whether `body` reads `family_member` directly or through a relative CTE in `outer`, respecting
/// any nested `WITH` clauses inside `body` that shadow an outer CTE name.
fn body_reads_relatives(body: &str, outer: &BTreeMap<String, bool>) -> bool {
    let is_query = query_block_regex();
    let inner_ctes = cte_bindings_in(body, outer);
    let surface = block_surface_sql(body, &is_query);
    if !relative_aliases_for(&surface, &inner_ctes).is_empty() {
        return true;
    }
    let cte_bodies: BTreeSet<(usize, usize)> = cte_clauses(body)
        .into_iter()
        .flat_map(|(_, defs)| defs.into_iter().map(|(_, s, e)| (s, e)))
        .collect();
    let mut top_parens: Vec<(usize, usize)> = sql_paren_spans(body);
    top_parens.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut cursor = 0usize;
    for (ps, pe) in top_parens {
        if ps < cursor {
            continue;
        }
        if cte_bodies.contains(&(ps, pe)) {
            cursor = pe;
            continue;
        }
        if is_query_block(&body[ps..pe], &is_query) {
            if body_reads_relatives(&body[ps..pe], &inner_ctes) {
                return true;
            }
            cursor = pe;
        }
    }
    false
}

/// CTE bindings in scope within `sql` (`name -> reads_family_member`), starting from `outer`.
fn cte_bindings_in(sql: &str, outer: &BTreeMap<String, bool>) -> BTreeMap<String, bool> {
    cte_bindings_for_offset(sql, usize::MAX, outer).0
}

/// CTE bindings visible at byte offset `rel_at` inside `sql`, plus whether `rel_at` lies inside
/// one of `sql`'s own CTE bodies. Non-recursive CTEs only expose earlier siblings inside their
/// bodies; recursive CTEs expose all siblings in the clause; the main query sees all CTEs.
fn cte_bindings_for_offset(sql: &str, rel_at: usize, outer: &BTreeMap<String, bool>) -> (BTreeMap<String, bool>, bool) {
    let clauses = cte_clauses(sql);
    let mut bindings = outer.clone();
    for (is_recursive, defs) in clauses {
        if !is_recursive {
            for (name, s, e) in defs {
                if s <= rel_at && rel_at <= e {
                    return (bindings, true);
                }
                let is_rel = body_reads_relatives(&sql[s..e], &bindings);
                bindings.insert(name, is_rel);
            }
        } else {
            for (name, _, _) in &defs {
                bindings.insert(name.clone(), false);
            }
            loop {
                let mut added = false;
                for (name, s, e) in &defs {
                    if bindings.get(name).copied().unwrap_or(false) {
                        continue;
                    }
                    if body_reads_relatives(&sql[*s..*e], &bindings) {
                        bindings.insert(name.clone(), true);
                        added = true;
                    }
                }
                if !added {
                    break;
                }
            }
            if defs.iter().any(|&(_, s, e)| s <= rel_at && rel_at <= e) {
                return (bindings, true);
            }
        }
    }
    (bindings, false)
}

/// Aliases bound to `family_member` or any relative CTE in `ctes` within `sql`.
fn relative_aliases_for(sql: &str, ctes: &BTreeMap<String, bool>) -> BTreeSet<String> {
    let clean = String::from_utf8(strip_sql_noise(sql)).expect("valid utf-8");
    let quoted = double_quoted_spans(&clean);
    let table_pat = r#"(?:only\s+(?:\(\s*((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*))\s*\)|((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)))|((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)))"#;
    let kw_pat = Regex::new(&format!(
        r"(?i)\b(?:from|join|update|into|using)\s+(?:\(\s*)*{table_pat}"
    ))
    .expect("keyword alias pattern");
    let table_kw_pat = Regex::new(&format!(
        r"(?i)(?:^|[;)]|\b(?:union|intersect|except)(?:\s+(?:all|distinct))?\b)\s*table\s+{table_pat}"
    ))
    .expect("table query pattern");
    let comma_pat = Regex::new(&format!(r"(?i),\s*{table_pat}")).expect("comma alias pattern");
    let next_alias = Regex::new(r#"(?i)^\s+(?:as\s+)?("(?:""|[^"])+"|[\p{L}_][\w$]*)"#).expect("next alias pattern");
    let mut out = BTreeSet::new();
    let mut record = |c: &regex::Captures<'_>, base: usize| {
        let m = c.get(0).expect("full match");
        let abs_start = base + m.start();
        let abs_end = base + m.end();
        if quoted.iter().any(|&(qs, qe)| abs_start >= qs && abs_start < qe) || clean[abs_end..].starts_with('_') {
            return;
        }
        let parts = sql_table_parts(
            c.get(1)
                .or_else(|| c.get(2))
                .or_else(|| c.get(3))
                .expect("table name")
                .as_str(),
        );
        if !resolves_to_family_member(&parts, ctes) {
            return;
        }
        let fallback = parts.last().cloned().unwrap_or_else(|| "family_member".to_string());
        let alias = match next_alias.captures(&clean[abs_end..]).map(|a| a[1].to_string()) {
            Some(raw) if raw.starts_with('"') => sql_ident(&raw),
            Some(raw) => {
                let a = raw.to_lowercase();
                if is_sql_clause_keyword(&a) { fallback } else { a }
            }
            None => fallback,
        };
        out.insert(alias);
    };
    for c in kw_pat.captures_iter(&clean) {
        let m = c.get(0).expect("full match");
        if m.as_str().get(..4).is_some_and(|s| s.eq_ignore_ascii_case("from")) && is_distinct_from(&clean, m.start()) {
            continue;
        }
        record(&c, 0);
    }
    for c in table_kw_pat.captures_iter(&clean) {
        record(&c, 0);
    }
    let bytes = clean.as_bytes();
    for (cs, ce) in from_using_clauses(&clean, &quoted) {
        let mut depth = 0usize;
        let mut depth_in = vec![0usize; ce - cs + 1];
        for (off, &b) in bytes[cs..ce].iter().enumerate() {
            depth_in[off] = depth;
            let abs = cs + off;
            if quoted.iter().any(|&(qs, qe)| abs >= qs && abs < qe) {
                continue;
            }
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth = depth.saturating_sub(1);
            }
        }
        for c in comma_pat.captures_iter(&clean[cs..ce]) {
            let m = c.get(0).expect("full match");
            if depth_in[m.start()] == 0 {
                record(&c, cs);
            }
        }
    }
    out
}

fn collect_relative_aliases(sql: &str, outer: &BTreeMap<String, bool>, out: &mut BTreeSet<String>) {
    let stmts = statement_spans(sql);
    if stmts.len() > 1 {
        for (ss, se) in stmts {
            collect_relative_aliases(&sql[ss..se], outer, out);
        }
        return;
    }
    let is_query = query_block_regex();
    let clauses = cte_clauses(sql);
    let mut bindings = outer.clone();
    let mut cte_bodies = BTreeSet::new();
    for (is_recursive, defs) in clauses {
        if !is_recursive {
            for (name, s, e) in defs {
                cte_bodies.insert((s, e));
                collect_relative_aliases(&sql[s..e], &bindings, out);
                let is_rel = body_reads_relatives(&sql[s..e], &bindings);
                bindings.insert(name, is_rel);
            }
        } else {
            for (name, s, e) in &defs {
                cte_bodies.insert((*s, *e));
                bindings.insert(name.clone(), false);
            }
            loop {
                let mut added = false;
                for (name, s, e) in &defs {
                    if bindings.get(name).copied().unwrap_or(false) {
                        continue;
                    }
                    if body_reads_relatives(&sql[*s..*e], &bindings) {
                        bindings.insert(name.clone(), true);
                        added = true;
                    }
                }
                if !added {
                    break;
                }
            }
            for (_, s, e) in defs {
                collect_relative_aliases(&sql[s..e], &bindings, out);
            }
        }
    }
    let surface = block_surface_sql(sql, &is_query);
    out.extend(relative_aliases_for(&surface, &bindings));
    let mut top_parens: Vec<(usize, usize)> = sql_paren_spans(sql);
    top_parens.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut cursor = 0usize;
    for (ps, pe) in top_parens {
        if ps < cursor {
            continue;
        }
        if cte_bodies.contains(&(ps, pe)) {
            cursor = pe;
            continue;
        }
        if is_query_block(&sql[ps..pe], &is_query) {
            collect_relative_aliases(&sql[ps..pe], &bindings, out);
            cursor = pe;
        }
    }
}

fn relative_aliases(sql: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    collect_relative_aliases(sql, &BTreeMap::new(), &mut out);
    out
}

/// Whether label filter `fragment` can filter one of `aliases`: its qualifier (`m` in
/// `m.sensitivity`) names one, it has none, or the qualifier is filled in at run time (`{a}`).
fn filters_alias(fragment: &str, aliases: &BTreeSet<String>) -> bool {
    let qualified = Regex::new(r#"(?i)(\{[^{}]*\}|"(?:""|[^"])+"|\b[\p{L}_][\w$]*)\s*\.\s*"?sensitivity\b"#)
        .expect("qualifier pattern");
    let bare = Regex::new(r#"(?i)(?:^|[^.\w}"])\s*"?sensitivity\b"#).expect("bare pattern");
    bare.is_match(fragment)
        || qualified.captures_iter(fragment).any(|c| {
            let q = sql_ident(&c[1]);
            q.starts_with('{') || aliases.contains(&q)
        })
}

/// The relations a query block names, by the alias it reads them under: `from observation o`,
/// `join family_member as m`, `from observation as "o"`, `from (family_member m join ...)`, or the
/// relation's own name when it gives none (each is also known by its own name). Stores the parsed
/// identifier parts so a quoted dot (`"f.m"`) is distinguished from schema qualification.
fn relation_aliases(sql: &str) -> BTreeMap<String, Vec<String>> {
    let table_pat = r#"(?:only\s+(?:\(\s*((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*))\s*\)|((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)))|((?:(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)\s*\.\s*)?(?:"(?:""|[^"])+"|[\p{L}_][\w$]*)))"#;
    let named = Regex::new(&format!(r"(?i)\b(?:from|join)\s+(?:\(\s*)*{table_pat}")).expect("relation pattern");
    let comma_pat = Regex::new(&format!(r"(?i),\s*{table_pat}")).expect("comma relation pattern");
    let next_alias = Regex::new(r#"(?i)^\s+(?:as\s+)?("(?:""|[^"])+"|[\p{L}_][\w$]*)"#).expect("alias pattern");
    let quoted = double_quoted_spans(sql);
    let mut out = BTreeMap::new();
    let mut record = |c: &regex::Captures<'_>, base: usize| {
        let m = c.get(0).expect("full match");
        let abs_start = base + m.start();
        let abs_end = base + m.end();
        if quoted.iter().any(|&(qs, qe)| abs_start >= qs && abs_start < qe) {
            return;
        }
        let parts = sql_table_parts(
            c.get(1)
                .or_else(|| c.get(2))
                .or_else(|| c.get(3))
                .expect("table name")
                .as_str(),
        );
        let mut aliased = false;
        if let Some(raw) = next_alias.captures(&sql[abs_end..]).map(|a| a[1].to_string()) {
            if raw.starts_with('"') {
                out.insert(sql_ident(&raw), parts.clone());
                aliased = true;
            } else {
                let alias = raw.to_lowercase();
                if !is_sql_clause_keyword(&alias) {
                    out.insert(alias, parts.clone());
                    aliased = true;
                }
            }
        }
        if !aliased {
            if let Some(short) = parts.last() {
                out.insert(short.clone(), parts.clone());
            }
            out.insert(parts.join("."), parts);
        }
    };
    for c in named.captures_iter(sql) {
        let m = c.get(0).expect("full match");
        if m.as_str().get(..4).is_some_and(|s| s.eq_ignore_ascii_case("from")) && is_distinct_from(sql, m.start()) {
            continue;
        }
        record(&c, 0);
    }
    let bytes = sql.as_bytes();
    for (cs, ce) in from_using_clauses(sql, &quoted) {
        let mut depth = 0usize;
        let mut depth_in = vec![0usize; ce - cs + 1];
        for (off, &b) in bytes[cs..ce].iter().enumerate() {
            depth_in[off] = depth;
            let abs = cs + off;
            if quoted.iter().any(|&(qs, qe)| abs >= qs && abs < qe) {
                continue;
            }
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth = depth.saturating_sub(1);
            }
        }
        for c in comma_pat.captures_iter(&sql[cs..ce]) {
            let m = c.get(0).expect("full match");
            if depth_in[m.start()] == 0 {
                record(&c, cs);
            }
        }
    }
    out
}

/// Mask SQL comments and single-quoted string literals with spaces, keeping all other bytes
/// (including parentheses and double-quoted identifiers) at their original offsets.
fn strip_sql_noise(sql: &str) -> Vec<u8> {
    let bytes = sql.as_bytes();
    let mut out = vec![b' '; bytes.len()];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut cdepth = 1usize;
            i += 2;
            while i < bytes.len() && cdepth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    cdepth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    cdepth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i] == b'\'' {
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
            continue;
        }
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
            out[start..i].copy_from_slice(&bytes[start..i]);
            continue;
        }
        out[i] = bytes[i];
        i += 1;
    }
    out
}

/// Mask SQL comments, string literals, and the interiors of nested parenthesised groups with
/// spaces while preserving `(` and `)` delimiters at their original byte offsets.
fn top_level_sql(sql: &str) -> String {
    let mut out = strip_sql_noise(sql);
    for (ps, pe) in sql_paren_spans(sql) {
        out[ps..pe].fill(b' ');
    }
    String::from_utf8(out).expect("valid utf-8")
}

/// Whether `sql` contains a `SELECT` or `TABLE` query at its own top level (outside nested parens).
fn is_query_block(sql: &str, is_query: &Regex) -> bool {
    is_query.is_match(top_level_sql(sql).trim())
}

/// Mask SQL comments, string literals, and only those nested parenthesised groups that are query
/// blocks (contain a top-level `SELECT`), preserving `(` and `)` delimiters so derived-table
/// aliases (`FROM ( ... ) r`) stay unbound while aliases inside parenthesised joins
/// (`FROM (family_member m JOIN ...)`) remain visible.
fn block_surface_sql(sql: &str, is_select: &Regex) -> String {
    let mut out = strip_sql_noise(sql);
    for (ps, pe) in sql_paren_spans(sql) {
        if is_query_block(&sql[ps..pe], is_select) {
            out[ps..pe].fill(b' ');
        }
    }
    String::from_utf8(out).expect("valid utf-8")
}

/// Parenthesised `(inner_start, inner_end)` byte spans in `sql`, skipping comments and quotes.
fn sql_paren_spans(sql: &str) -> Vec<(usize, usize)> {
    let bytes = sql.as_bytes();
    let mut stack = Vec::new();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut cdepth = 1usize;
            i += 2;
            while i < bytes.len() && cdepth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    cdepth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    cdepth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i] == b'\'' {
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
            continue;
        }
        if bytes[i] == b'"' {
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
            continue;
        }
        if bytes[i] == b'(' {
            stack.push(i + 1);
        } else if bytes[i] == b')'
            && let Some(open) = stack.pop()
        {
            spans.push((open, i));
        }
        i += 1;
    }
    spans
}

/// Narrow a query block's top-level text to the single `;` / `UNION` / `INTERSECT` / `EXCEPT`
/// branch containing `rel_at` (byte offset relative to the block start).
fn branch_slice(top: &str, rel_at: usize) -> &str {
    let sep = Regex::new(r"(?i);|\b(?:union|intersect|except)\b").expect("branch separator");
    let mut start = 0usize;
    for m in sep.find_iter(top) {
        if rel_at < m.start() {
            return &top[start..m.start()];
        }
        start = m.end();
    }
    &top[start..]
}

/// The relation aliases in scope at byte offset `at` inside `sql`: an alias binds within its own
/// query block (`SELECT ...`) and blocks nested inside it, and an inner binding shadows an outer
/// one. Sibling `UNION`/`INTERSECT`/`EXCEPT` branches and sibling subqueries do not leak aliases.
fn aliases_at(sql: &str, at: usize) -> BTreeMap<String, String> {
    let is_query = query_block_regex();
    let fam_table = names_family_member();
    let mut blocks = vec![(0usize, sql.len())];
    for (s, e) in sql_paren_spans(sql) {
        if s <= at && at <= e && is_query_block(&sql[s..e], &is_query) {
            blocks.push((s, e));
        }
    }
    // Outermost to innermost so inner bindings shadow outer bindings.
    blocks.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut env = BTreeMap::new();
    let mut ctes = BTreeMap::new();
    for (s, e) in blocks {
        let block = &sql[s..e];
        let rel_at = at.saturating_sub(s);
        let (stmt_s, stmt_e) = statement_spans(block)
            .into_iter()
            .find(|&(ss, se)| ss <= rel_at && rel_at <= se)
            .unwrap_or((0, block.len()));
        let (block_ctes, in_cte_body) = cte_bindings_for_offset(&block[stmt_s..stmt_e], rel_at - stmt_s, &ctes);
        ctes = block_ctes;
        if in_cte_body {
            continue;
        }
        let surface = block_surface_sql(block, &is_query);
        let branch = branch_slice(&surface, rel_at);
        let explicit = relation_aliases(branch);
        for (alias, parts) in &explicit {
            let resolved = if parts.len() == 1 {
                if let Some(&is_rel) = ctes.get(&parts[0]) {
                    if is_rel {
                        "family_member".to_string()
                    } else {
                        format!("cte:{}", parts[0])
                    }
                } else {
                    parts[0].clone()
                }
            } else {
                parts.join(".")
            };
            env.insert(alias.clone(), resolved);
        }
        if fam_table.is_match(branch) || ctes.values().any(|&is_rel| is_rel) {
            for alias in relative_aliases_for(branch, &ctes) {
                if !explicit.contains_key(&alias) {
                    env.insert(alias, "family_member".to_string());
                }
            }
        }
    }
    env
}

fn is_family_member_table(table: &str) -> bool {
    table == "family_member" || table.ends_with(".family_member")
}

/// Whether a complete query block `sql` (a query literal, or a view's or function's body) filters a
/// relative on its labels: some label filter in it is unqualified, is qualified at run time (`{a}`),
/// or is qualified by an alias that resolves in its enclosing query-block scope to `family_member`
/// (or to no named relation). A filter on another relation in scope—including an inner subquery
/// whose alias shadows an outer `family_member` alias—is that relation's (#328 review round 15).
fn filters_relatives(sql: &str) -> bool {
    let label = Regex::new(r"(?i)\bsensitivity\b").expect("label pattern");
    let qualifier =
        Regex::new(r#"(?i)(\{[^{}]*\}|"(?:""|[^"])+"|\b[\p{L}_][\w$]*)\s*\.\s*"?$"#).expect("qualifier pattern");
    sensitivity_filter_spans(sql).into_iter().any(|(start, end)| {
        let mut saw_label = false;
        for l in label.find_iter(&sql[start..end]) {
            saw_label = true;
            let at = start + l.start();
            let Some(q) = qualifier.captures(&sql[..at]).map(|c| sql_ident(&c[1])) else {
                return true;
            };
            if q.starts_with('{') {
                return true;
            }
            let relations = aliases_at(sql, at);
            if relations.get(&q).is_none_or(|table| is_family_member_table(table)) {
                return true;
            }
        }
        !saw_label
    })
}

fn sql_scan(literals: &[Literal]) -> SqlScan {
    let (table, held, relation) = (names_family_member(), reads_held_member_labels(), names_relation());
    let normal = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let reads_relatives = literals.iter().any(|l| table.is_match(&l.sql) || held.is_match(&l.sql));
    let aliases: BTreeSet<String> = literals
        .iter()
        .filter(|l| table.is_match(&l.sql))
        .flat_map(|l| relative_aliases(&l.sql))
        .collect();
    let mut filters = Vec::new();
    let mut fragments = Vec::new();
    for l in literals {
        let has_filter = has_sensitivity_filter(&l.sql);
        let fragment = has_filter && !relation.is_match(&l.sql);
        // a held relative's labels are read through `oh_held_is_sensitive` only (#328 review round 5)
        // a complete query counts when one of its label filters is the relative's ([`filters_relatives`])
        let direct = (has_filter && table.is_match(&l.sql) && filters_relatives(&l.sql)) || held.is_match(&l.sql);
        // a fragment counts with this file's relative queries when it filters the table they read
        // (#328 review round 14: an observation filter beside a gated relative query is not one)
        if direct || (fragment && reads_relatives && filters_alias(&l.sql, &aliases)) {
            filters.push((l.line, normal(&l.sql)));
        } else if fragment {
            fragments.push((l.line, normal(&l.sql), l.owner.clone()));
        }
    }
    SqlScan {
        reads_relatives,
        aliases,
        filters,
        fragments,
    }
}

/// The literals of `text` that filter a relative on its labels, by line: a query on `family_member`
/// with a label filter; any read of a held relative's labels (`'member'->'sensitivity'`); or a filter
/// fragment (a literal that names no relation) in a file whose queries read relatives, whichever
/// function holds it (#328 review round 5: a helper's literal, not only the query's own function's).
fn sql_label_filters(text: &str) -> Vec<(usize, String)> {
    let mut literals = Vec::new();
    string_literals(&parse(text, "a probe"), None, &mut literals);
    sql_scan(&literals).filters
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
/// reads `family_member` and filters on labels, unless it is the rule itself ([`SQL_RULE`]); and any
/// that reads a held relative's labels. Each is judged on what it reads, never excused by a mention of
/// the restriction elsewhere in its body (#328 review round 5: `oh_document_is_sensitive` calls
/// `oh_held_is_sensitive`, which once excused a bare label filter beside it).
fn migration_label_filters(migrations: &[(String, String)]) -> Vec<String> {
    let (table, held) = (names_family_member(), reads_held_member_labels());
    let (live, ambiguous) = live_definitions(migrations);
    live.into_iter()
        .filter(|(_, key, def)| {
            (key != SQL_RULE && has_sensitivity_filter(def) && table.is_match(def) && filters_relatives(def))
                || held.is_match(def)
        })
        .map(|(file, key, _)| format!("{file}: {key} filters relatives on their labels without the restriction"))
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
                other != rel && s.reads_relatives && names.contains(owner) && filters_alias(sql, &s.aliases)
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
