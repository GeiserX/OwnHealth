//! Every lock of the review lock order is taken in `ownhealth-core/src/lock_set.rs`, through its
//! plans and sets, and nowhere else. This test reads every crate's `src` and `examples` and fails on a
//! lock of the order taken anywhere else. It reads Rust and SQL with their own parsers, never by hand:
//!
//! - **Rust**: `proc-macro2` cuts each file into tokens with the lexer proc macros use, so comments
//!   are gone before anything is read, and `syn` decodes each string literal as the compiler does
//!   (every escape, `\u{7_5}` too, line continuations, raw strings with any number of `#`, byte and C
//!   strings). A doc comment is a `#[doc]` attribute there, and is skipped.
//! - **SQL**: PostgreSQL's own parser and scanner (`pg_query`, libpg_query, a dev-dependency of this
//!   test only) read the literal as PostgreSQL 17 does: comments that end at a line feed or a carriage
//!   return, nested comments, `E''` strings, dollar quotes with any tag, `U&"..."` names.
//!
//! A literal fails when:
//!
//! - it holds a statement whose parse tree has a row lock clause (`LockingClause`: `FOR UPDATE`, `FOR
//!   NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`) or a `LOCK` statement, and names a relation of the
//!   order's tables (`GUARDED`) anywhere in that tree: a join, a derived table, a subquery, a CTE,
//!   `USING`, `UPDATE ... FROM`, `TABLE x`. Every relation of the statement counts, so no alias, `OF`
//!   list or nesting hides one, and a name that is no relation (a column, `IS DISTINCT FROM document`)
//!   is none;
//! - it is SQL with a `format!` piece (`{name}`, `{}`) and a lock clause: the parser cannot tell what
//!   the program puts there, so it fails until its exact text is reviewed in `AUDITED`. A piece where
//!   the lock strength goes (`FOR {mode}`) counts as a lock clause;
//! - PostgreSQL cannot parse it and its scanner finds a lock clause in it (a fragment), or its scanner
//!   cannot cut it and its text has lock words;
//! - it runs SQL the parser reads as a string (a `DO` block, a function or procedure body, `EXECUTE`):
//!   each string constant of it is read as SQL of its own, and one that locks, that cannot be read, or
//!   that a piece supplies fails;
//! - it names the key of a blob, export, blob copy or mail-move advisory lock.
//!
//! A file also fails when it calls `LockSet::acquire_unplanned` (the lock tests' way past the one door,
//! `testing` feature only) or builds SQL with `QueryBuilder` (`BUILDERS` lists a reviewed file).
//!
//! Each rule that is not the parse tree itself fails closed: a literal it cannot read as SQL fails when
//! it has lock words, so a misread can add a false alarm but never hide a lock. The literals of one
//! `concat!` are read joined, as the compiler joins them; an argument that is no literal (a constant,
//! another macro) joins as a piece. Test modules in their own files (`tests.rs`, `tests/`) are skipped:
//! their gates lock rows on purpose.
//!
//! Out of scope: SQL the program joins at run time from pieces that are each no lock alone
//! (`format!("{} {}", "for", "update")`), and locks inside functions that migrations define. The order
//! of the calls into `lock_set.rs` is checked as the code runs: a debug build refuses a lock that ranks
//! below one its transaction holds (`LockSet::acquire`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use pg_query::protobuf::Token;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex::Regex;
use serde_json::Value;

// Locks that stay outside the primitive, each a whole statement as the scan normalizes it, with the
// reason it keeps the lock order. None locks a document, an imaging import or a candidate row: those
// rows close the order (a debug build refuses an earlier lock after one of them), so they are taken
// through `lock_set.rs`, where the order check records them.
const AUDITED: &[(&str, &str)] = &[
    // Detail reads take the profile, then only the proposal row.
    (
        "ownhealth-core/src/documents/import_transfer.rs",
        "select t.*, false as expired, 'open'::text as review_status from import_transfer t join review_item r on r.id = t.proposal_id where t.proposal_id = $1 and t.profile_id = $2 and r.status = 'open' for share of r",
    ),
    // The study importer takes its profile and import locks before opening or refreshing an item.
    (
        "ownhealth-imaging/src/import.rs",
        "select id from review_item where kind = $1 and status = 'open' and ref_table = 'imaging_import' and ref_id = $2 and payload->>'study_uid' = $3 order by created_at, id limit 1 for update",
    ),
    // PDF and OCR import hold the profile and document before merging pending pages.
    (
        "ownhealth-ingest-pdf/src/import.rs",
        "select id, payload from review_item where document_id = $1 and kind = 'pending_document' and status = 'open' for update",
    ), // An OAuth token check locks its consent row, then the token and its user (`access::mcp_principal`):
    // OAuth tables only, the lock clauses of one statement built in place.
    ("ownhealth-core/src/access.rs", "for share of c"),
    ("ownhealth-core/src/access.rs", "for share of t, u"),
    // A transfer locks its own row (`of t`); its proposal's review item is read, not locked. A document
    // token (`$4`) sees only document transfers.
    (
        "ownhealth-core/src/documents/import_transfer.rs",
        "select t.*, (t.expires_at <= clock_timestamp()) as expired, r.status as review_status from import_transfer t left join review_item r on r.id = t.proposal_id where t.id = $1 and t.token_id = $2 and t.profile_id = $3 and (not $4 or t.kind = 'document') for update of t",
    ),
    // A FHIR import locks its version rows (`of f`) in a projection table, which the function checks
    // against observation, the family table and `records::KINDS` before it builds the statement.
    ("ownhealth-core/src/fhir/versions.rs", "for update of f"),
    // A key slot's table: `profile_key` or `pending_key` (`Slot::table`).
    (
        "ownhealth-core/src/keys.rs",
        "select wrapped_dek, kek_fingerprint from {table} where {column} = $1 for share",
    ),
    // A lifecycle row, in a table checked against `LIFECYCLE_TABLES` (clinical records only).
    (
        "ownhealth-core/src/lifecycle.rs",
        "select * from {t} where id = $1 for update",
    ),
    // The record a change replaces: observation or a `records::KINDS` table.
    (
        "ownhealth-mcp/src/tools/records/changes.rs",
        "select id from {table} where id = $1 for update",
    ),
    // Rederivation locks the observations it rewrites (`of o`); the document is read for its language.
    (
        "ownhealth-normalize/src/store.rs",
        "select o.*, d.language as doc_lang, d.provider_name, p.household_id as household_id, p.sex_at_birth, p.birth_date, s.kind as src_kind, o.effective_at::date as effective_date from observation o join profile p on p.id = o.profile_id left join src s on s.id = o.src_id left join document d on d.id = o.document_id where o.status = 'current' and o.superseded_at is null and o.category = 'laboratory' and ($1::uuid is null or o.profile_id = $1) and ($2::timestamptz is null or o.effective_at >= $2) order by o.profile_id, o.effective_at, o.id for update of o",
    ),
    // Partition maintenance locks the wearable sample tables (`partition::TABLE`, `AHEAD` and their
    // partitions) and no row of the order.
    (
        "ownhealth-ops/src/partition.rs",
        "lock table {table} in access exclusive mode",
    ),
    (
        "ownhealth-ops/src/partition.rs",
        "lock table {table} in share row exclusive mode",
    ),
    (
        "ownhealth-ops/src/partition.rs",
        "lock table {ahead} in share row exclusive mode",
    ),
    (
        "ownhealth-ops/src/partition.rs",
        "lock table {table} in share row exclusive mode",
    ),
    (
        "ownhealth-ops/src/partition.rs",
        "lock table {ahead} in share row exclusive mode",
    ),
    (
        "ownhealth-ops/src/partition.rs",
        "lock table only {table} in access share mode",
    ),
    // A column list from a constant (`EDGE_COLUMNS`, `NOTE_COLS`, `DIRECTIVE_COLS`, `CYCLE_COLS`, the
    // quarantine `COLS`): the row of its own table, none of the review order. A released mail takes its
    // review-order place through the mail-move advisory key, not this row.
    (
        "ownhealth-core/src/family.rs",
        "select {edge_columns} from family_edge where profile_id = $1 and status = 'current' and (from_member_id = $2 or to_member_id = $2) for update",
    ),
    (
        "ownhealth-core/src/notes.rs",
        "select {note_cols} from note where id = $1 for update",
    ),
    (
        "ownhealth-core/src/notes.rs",
        "select {note_cols} from note where id = $1 for update",
    ),
    (
        "ownhealth-core/src/notes.rs",
        "select {note_cols} from note where profile_id = $1 and kind = $2 and status = 'current' for update",
    ),
    (
        "ownhealth-core/src/private_records.rs",
        "select {directive_cols} from care_directive where id = $1 for update",
    ),
    (
        "ownhealth-core/src/private_records.rs",
        "select {directive_cols} from care_directive where id = $1 for update",
    ),
    (
        "ownhealth-core/src/private_records.rs",
        "select {cycle_cols} from cycle_entry where id = $1 for update",
    ),
    (
        "ownhealth-core/src/private_records.rs",
        "select {cycle_cols} from cycle_entry where id = $1 for update",
    ),
    (
        "ownhealth-core/src/quarantine.rs",
        "select {cols} from quarantine_item where id = $1 for update",
    ),
    // Cycle rows (`cycle_entry`, `cycle_interval`, none of the review order), each taken after the
    // profile's period lock (`cycle_history::lock_profile_periods`, step 2) and, on a withdrawal, after
    // the document row its plan locked. `{table}` is one of the two cycle tables; `{column}` its link
    // column in `cycle_source_link`.
    (
        "ownhealth-core/src/cycle_history.rs",
        "select {interval_cols} from cycle_interval where id = $1 and profile_id = $2 for update",
    ),
    (
        "ownhealth-core/src/cycle_history.rs",
        "select status from {table} where id = $1 and profile_id = $2 for update",
    ),
    (
        "ownhealth-ingest-structured/src/retract.rs",
        "select f.id from {table} f where f.status in ('current', 'provisional') and (f.src_id in (select id from src where document_id = $1) or f.id in (select l.{column} from cycle_source_link l join src s on s.id = l.src_id where s.document_id = $1)) order by f.id for update",
    ),
    // Not a `format!` string: `'{}'` is SQL's empty array. A journal note row, none of the review order.
    (
        "ownhealth-mcp/src/tools/records/changes.rs",
        "select id, src_id, sensitivity <> '{}' from note where profile_id = $1 and attach_to = $2 and status = 'current' and kind = 'journal' for share",
    ),
];

/// The tables of the review lock order whose rows a path locks only through `lock_set.rs`. `profile`
/// (step 1, which a path takes first and in UUID order) stays out: a path may lock its one profile
/// directly before anything else.
const GUARDED: &[&str] = &[
    "document",
    "review_item",
    "candidate_row",
    "imaging_import",
    "source",
    "genome_dataset",
    "imaging_study",
];

/// The key prefixes of the advisory locks of the review lock order (`lock_set.rs`).
const ADVISORY_KEYS: &[&str] = &[
    "ownhealth.blob:",
    "ownhealth:exports:",
    "ownhealth.blob_copy",
    "ownhealth.mail_move",
];

/// Where the scan reads Rust: each crate's library and binaries, and its examples.
const SOURCE_DIRS: &[&str] = &["src", "examples"];

/// The only file that takes these locks.
const PRIMITIVE: &str = "ownhealth-core/src/lock_set.rs";

/// Calls past the one door: the lock tests' own acquisition, never for a crate's `src`.
const FORBIDDEN_CALLS: &[&str] = &["acquire_unplanned"];

/// The files that build SQL with `QueryBuilder`, with the reason none of it locks. None does today.
const BUILDERS: &[(&str, &str)] = &[];

const LOCKED_GUARDED: &str = "names a table of the review order in a statement that locks";
const UNPARSED: &str = "is a fragment of SQL with a lock clause that PostgreSQL cannot parse";
const PIECE: &str = "is a fragment: a statement `format!` fills in, with a lock clause, cannot be checked";
const NOT_PLAIN: &str = "locks in SQL that is not plain (a U& name or string, UESCAPE, an E'' or dollar-quoted constant, a carriage return, or an alias spelled as a table of the review order): write it plainly";
const BODY: &str =
    "runs SQL the parser reads as a string (a DO block, a function body, EXECUTE) that locks or is out of view";

/// What a `concat!` argument that is no literal joins as: a `format!` piece the scan cannot read.
const GAP: &str = "{ohgap}";

/// A string literal of a Rust file, or the literals of one `concat!` call joined, as the program sees
/// them.
#[derive(Debug)]
struct Literal {
    line: usize,
    /// The text, with each `concat!` argument that is no literal as a piece ([`GAP`]).
    text: String,
    /// The literals alone, joined: what an advisory key can be spelled in.
    literals: String,
}

/// What the scan reads of one file: its string literals and the identifiers of its code.
#[derive(Debug, Default)]
struct Source {
    literals: Vec<Literal>,
    idents: Vec<(usize, String)>,
}

/// Read `code` with the Rust lexer (`proc-macro2`) and decode its literals with `syn`.
fn read_source(code: &str) -> anyhow::Result<Source> {
    let stream = TokenStream::from_str(code).map_err(|error| anyhow::anyhow!("not Rust: {error}"))?;
    let mut source = Source::default();
    read_tokens(stream, &mut source);
    Ok(source)
}

fn line(tree: &TokenTree) -> usize {
    tree.span().start().line
}

/// The text a string literal holds, as the compiler decodes it; None for any other literal.
fn string_value(literal: &proc_macro2::Literal) -> Option<String> {
    match syn::Lit::new(literal.clone()) {
        syn::Lit::Str(text) => Some(text.value()),
        syn::Lit::ByteStr(bytes) => Some(String::from_utf8_lossy(&bytes.value()).into_owned()),
        syn::Lit::CStr(text) => Some(text.value().to_string_lossy().into_owned()),
        _ => None,
    }
}

/// `#[doc = ...]`, `#![doc = ...]`: what a doc comment becomes.
fn is_doc(group: &proc_macro2::Group) -> bool {
    group.delimiter() == Delimiter::Bracket
        && matches!(group.stream().into_iter().next(), Some(TokenTree::Ident(ident)) if ident == "doc")
}

fn punct(tree: Option<&TokenTree>, c: char) -> bool {
    matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

fn read_tokens(stream: TokenStream, source: &mut Source) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        let tree = &tokens[i];
        match tree {
            TokenTree::Punct(p) if p.as_char() == '#' => {
                let at = if punct(tokens.get(i + 1), '!') { i + 2 } else { i + 1 };
                if let Some(TokenTree::Group(group)) = tokens.get(at)
                    && is_doc(group)
                {
                    i = at + 1;
                    continue;
                }
            }
            TokenTree::Ident(ident) if ident == "concat" && punct(tokens.get(i + 1), '!') => {
                if let Some(TokenTree::Group(group)) = tokens.get(i + 2) {
                    let joined = concat_call(line(tree), group, source);
                    source.literals.push(joined);
                    i += 3;
                    continue;
                }
            }
            TokenTree::Ident(ident) => source.idents.push((line(tree), ident.to_string())),
            TokenTree::Group(group) => read_tokens(group.stream(), source),
            TokenTree::Literal(literal) => {
                if let Some(text) = string_value(literal) {
                    source.literals.push(Literal {
                        line: line(tree),
                        literals: text.clone(),
                        text,
                    });
                }
            }
            TokenTree::Punct(_) => {}
        }
        i += 1;
    }
}

/// A `concat!` call's arguments joined, as the compiler joins them: an argument that is one string
/// literal joins as its text, any other (a constant, `env!`, `stringify!`, a nested `concat!`) as a
/// piece ([`GAP`]). Such an argument is also read on its own, so a literal inside it is still scanned.
fn concat_call(line: usize, group: &proc_macro2::Group, source: &mut Source) -> Literal {
    let (mut text, mut literals) = (String::new(), String::new());
    let tokens: Vec<TokenTree> = group.stream().into_iter().collect();
    for argument in tokens.split(|tree| punct(Some(tree), ',')) {
        match argument {
            [] => {}
            [TokenTree::Literal(literal)] if string_value(literal).is_some() => {
                let value = string_value(literal).unwrap_or_default();
                text.push_str(&value);
                literals.push_str(&value);
            }
            _ => {
                text.push_str(GAP);
                read_tokens(argument.iter().cloned().collect(), source);
            }
        }
    }
    Literal { line, text, literals }
}

/// `sql` without its `/* */` comments (nested, as PostgreSQL nests them) and `--` comments, each one
/// read as a space. Quotes are not followed: this only says which words come before a piece, and a
/// comment opener inside a constant at worst makes a piece read as a lock strength, which fails.
fn without_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    let mut depth = 0usize;
    while !rest.is_empty() {
        if rest.starts_with("/*") {
            depth += 1;
            rest = &rest[2..];
        } else if depth > 0 && rest.starts_with("*/") {
            depth -= 1;
            rest = &rest[2..];
            if depth == 0 {
                out.push(' ');
            }
        } else if depth == 0 && rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
            out.push(' ');
        } else {
            let c = rest.chars().next().unwrap_or_default();
            if depth == 0 {
                out.push(c);
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

struct Scan {
    /// A `format!` piece: `{name}`, `{0}`, `{}`, with a format spec; `{{` and `}}` are literal braces.
    piece: Regex,
    /// A lock clause in text the scanner cannot cut into tokens (a quote or a comment it cannot close).
    loose: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            piece: Regex::new(r"\{\{|\}\}|\{(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]*)(?::[^{}]*)?\}")?,
            loose: Regex::new(
                r#"\bfor\s+(?:no\s+key\s+update|key\s+share|update|share)\b|(?:^|;)\s*lock\s+(?:table\b|only\b|[a-z_"][a-z0-9_."$]*(?:\s*\*)?(?:\s*,\s*[a-z_"][a-z0-9_."$]*(?:\s*\*)?)*\s+in\b)"#,
            )?,
        })
    }

    /// `text` with each `format!` piece replaced: a lock strength where one goes (when `strengths`),
    /// else a name no table has (`ohpiece<n>`), so a piece that names a relation shows in the parse tree.
    fn with_pieces(&self, text: &str, strengths: bool) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (n, found) in self.piece.find_iter(text).enumerate() {
            out.push_str(&text[last..found.start()]);
            last = found.end();
            match found.as_str() {
                "{{" => out.push('{'),
                "}}" => out.push('}'),
                _ => {
                    // The words before the piece as PostgreSQL reads them: `for /* row lock */ {mode}`
                    // puts the piece where a lock strength goes.
                    let lower = without_comments(&out.to_ascii_lowercase());
                    let before: Vec<&str> = lower.split_whitespace().rev().take(2).collect();
                    match before.as_slice() {
                        ["for", ..] | ["key", "no"] if strengths => out.push_str("update"),
                        ["key", ..] if strengths => out.push_str("share"),
                        _ => out.push_str(&format!("ohpiece{n}")),
                    }
                }
            }
        }
        out.push_str(&text[last..]);
        out
    }

    /// Why a literal's lock needs review, if it does (see the module notes).
    fn verdict(&self, text: &str) -> Option<&'static str> {
        let pieces = self
            .piece
            .find_iter(text)
            .any(|piece| !matches!(piece.as_str(), "{{" | "}}"));
        let sql = self.with_pieces(text, true);
        let Some(tokens) = tokens(&sql) else {
            // PostgreSQL's scanner cannot cut it: a lock clause in its text is a fragment.
            return self.loose.is_match(&sql.to_ascii_lowercase()).then_some(UNPARSED);
        };
        let lexed: Vec<String> = tokens.iter().map(|(_, word)| word.clone()).collect();
        if runs_a_body(&lexed) {
            // The parser reads a body as a string constant: read each one as SQL of its own. A body that
            // a piece supplies, or that cannot be read, is out of view and fails.
            let bodies: Vec<&str> = tokens
                .iter()
                .filter(|(kind, _)| *kind == Token::Sconst as i32 || *kind == Token::Usconst as i32)
                .map(|(_, word)| word.as_str())
                .collect();
            if bodies.is_empty() && pieces && starts_a_statement(&lexed) {
                return Some(BODY);
            }
            for body in bodies {
                // Only a plain '...' or $tag$...$tag$ body is read: an E'' or U&'' one can spell any word
                // with escapes. A body gets the full verdict (its own bodies too); a PL/pgSQL body, which
                // PostgreSQL's SQL parser does not read, also fails on any lock word, wherever it stands.
                let Some(body) = unquote(body) else {
                    return Some(BODY);
                };
                let unparsed = pg_query::parse(&body).is_err();
                if self.verdict(&body).is_some() || (unparsed && words(&body).is_none_or(|words| lock_words(&words))) {
                    return Some(BODY);
                }
            }
        }
        match pg_query::parse(&sql) {
            Ok(parsed) => {
                let tree = serde_json::to_value(&parsed.protobuf).expect("a parse tree serializes");
                for statement in tree["stmts"].as_array().into_iter().flatten() {
                    let mut found = Found::default();
                    found.walk(statement);
                    // What a piece holds is unknown SQL, whatever the tree around it names.
                    if pieces && (found.lock || has_lock(&lexed)) {
                        return Some(PIECE);
                    }
                    // A lock in SQL the guard does not model is refused, not read.
                    if found.lock && (found.alias_guarded || not_plain(&sql, &tokens)) {
                        return Some(NOT_PLAIN);
                    }
                    if found.lock && found.guarded {
                        return Some(LOCKED_GUARDED);
                    }
                }
                None
            }
            // Not a statement PostgreSQL can run alone: a fragment, a message, a piece where no name goes.
            Err(_) if !has_lock(&lexed) => None,
            Err(_) if pieces => {
                // A message such as "no text for {key}" reads as a lock only through the piece: it fails
                // when its own words lock, or when it starts as a statement does.
                let own = words(&self.with_pieces(text, false)).is_some_and(|own| has_lock(&own));
                (own || starts_a_statement(&lexed)).then_some(PIECE)
            }
            Err(_) => Some(UNPARSED),
        }
    }

    /// The literals of `code` whose lock needs review, normalized, with their line.
    fn source_locks(&self, code: &str) -> Vec<(usize, String, &'static str)> {
        let source = read_source(code).expect("the probe is Rust");
        self.literal_locks(&source)
    }

    fn literal_locks(&self, source: &Source) -> Vec<(usize, String, &'static str)> {
        let mut found: Vec<_> = source
            .literals
            .iter()
            .filter_map(|literal| Some((literal.line, normalize(&literal.text), self.verdict(&literal.text)?)))
            .collect();
        found.sort_by_key(|(line, ..)| *line);
        found
    }

    /// The lines of literals that name an advisory lock key of the review order, alone or joined by a
    /// `concat!` (its literals read together, whatever arguments stand between them).
    fn advisory_keys(&self, code: &str) -> Vec<(usize, &'static str)> {
        advisory_keys(&read_source(code).expect("the probe is Rust"))
    }

    fn walk(
        &self,
        crates: &Path,
        dir: &Path,
        violations: &mut Vec<String>,
        audited: &mut BTreeSet<usize>,
    ) -> anyhow::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                self.walk(crates, &path, violations, audited)?;
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let name = path.strip_prefix(crates)?.to_string_lossy();
                if name == PRIMITIVE || name.ends_with("/tests.rs") || name.contains("/tests/") {
                    continue;
                }
                let source =
                    read_source(&fs::read_to_string(&path)?).map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
                for (line, key) in advisory_keys(&source) {
                    violations.push(format!("{name}:{line}: the {key} advisory lock"));
                }
                for (line, call) in forbidden_calls(&source) {
                    violations.push(format!("{name}:{line}: {call}, the lock tests' way past lock_planned"));
                }
                if !BUILDERS.iter().any(|(file, _)| *file == name) {
                    for line in builders(&source) {
                        violations.push(format!("{name}:{line}: SQL built with QueryBuilder"));
                    }
                }
                for (line, sql, why) in self.literal_locks(&source) {
                    match audited_lock(&name, &sql, audited) {
                        Some(index) => {
                            audited.insert(index);
                        }
                        None => violations.push(format!("{name}:{line}: {why}: {sql}")),
                    }
                }
            }
        }
        Ok(())
    }
}

fn advisory_keys(source: &Source) -> Vec<(usize, &'static str)> {
    let mut found: Vec<(usize, &'static str)> = source
        .literals
        .iter()
        .filter_map(|literal| {
            let text = literal.literals.to_ascii_lowercase();
            let key = ADVISORY_KEYS.iter().find(|key| text.contains(**key))?;
            Some((literal.line, *key))
        })
        .collect();
    found.sort_by_key(|(line, _)| *line);
    found
}

/// The lines of code that name a call past the one door.
fn forbidden_calls(source: &Source) -> Vec<(usize, &'static str)> {
    source
        .idents
        .iter()
        .filter_map(|(line, ident)| Some((*line, *FORBIDDEN_CALLS.iter().find(|call| **call == ident)?)))
        .collect()
}

/// The lines of code that name `QueryBuilder`.
fn builders(source: &Source) -> Vec<usize> {
    source
        .idents
        .iter()
        .filter(|(_, ident)| ident == "QueryBuilder")
        .map(|(line, _)| *line)
        .collect()
}

/// PostgreSQL's tokens of `sql` with their kind, lower case, comments out: None when its scanner cannot
/// cut it (a quote or a comment it cannot close).
fn tokens(sql: &str) -> Option<Vec<(i32, String)>> {
    let scanned = pg_query::scan(sql).ok()?;
    Some(
        scanned
            .tokens
            .iter()
            .filter(|token| !is_comment(token.token))
            .filter_map(|token| {
                let word = sql.get(token.start as usize..token.end as usize)?;
                Some((token.token, word.to_ascii_lowercase()))
            })
            .collect(),
    )
}

/// PostgreSQL's words of `sql`, as [`tokens`] cuts them.
fn words(sql: &str) -> Option<Vec<String>> {
    Some(tokens(sql)?.into_iter().map(|(_, word)| word).collect())
}

/// Whether the words start as a statement does, in any statement of the literal.
fn starts_a_statement(words: &[String]) -> bool {
    words.split(|word| word == ";").any(|statement| {
        matches!(
            statement.first().map(String::as_str),
            Some(
                "select"
                    | "with"
                    | "update"
                    | "delete"
                    | "insert"
                    | "merge"
                    | "lock"
                    | "table"
                    | "values"
                    | "do"
                    | "create"
                    | "execute"
                    | "call"
                    | "("
            )
        )
    })
}

/// SQL whose statements the parser reads as a string constant: a `DO` block, a function or procedure
/// body, or an `EXECUTE` of one (PL/pgSQL's too, inside a body). Every statement of the literal counts,
/// not only the first: `select 1; do $$ ... $$` runs a body too.
fn runs_a_body(words: &[String]) -> bool {
    words.split(|word| word == ";").any(|statement| {
        let word = |i: usize| statement.get(i).map(String::as_str);
        match word(0) {
            Some("do") => true,
            Some("create") => {
                let kind = if word(1) == Some("or") && word(2) == Some("replace") {
                    3
                } else {
                    1
                };
                matches!(word(kind), Some("function" | "procedure"))
            }
            _ => statement.iter().any(|word| word == "execute"),
        }
    })
}

/// The text of a string constant as PostgreSQL's scanner cut it, for the plain forms only (`'...'`,
/// `$tag$...$tag$`). None for any other (`E'...'`, `U&'...'`), which the caller treats as unreadable.
fn unquote(constant: &str) -> Option<String> {
    if let Some(rest) = constant.strip_prefix('$') {
        let tag_end = rest.find('$')?;
        let tag = &constant[..tag_end + 2];
        return constant.strip_prefix(tag)?.strip_suffix(tag).map(str::to_string);
    }
    let inner = constant.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.replace("''", "'"))
}

fn is_comment(token: i32) -> bool {
    token == Token::SqlComment as i32 || token == Token::CComment as i32
}

/// A row lock clause (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`) or a `LOCK`
/// statement (`LOCK TABLE x`, `LOCK ONLY x`, `LOCK x` then `IN`, `NOWAIT`, a comma or the end) among
/// PostgreSQL's tokens (comments out, constants and quoted names whole).
fn has_lock(words: &[String]) -> bool {
    let word = |i: usize| words.get(i).map(String::as_str);
    words.iter().enumerate().any(|(i, w)| {
        (w == "for" && matches!(word(i + 1), Some("update" | "share" | "no" | "key")))
            || (w == "lock"
                && (i == 0 || words[i - 1] == ";")
                && (matches!(word(i + 1), Some("table" | "only"))
                    || (word(i + 1).is_some()
                        && matches!(word(i + 2), None | Some("in" | "nowait" | "," | ";" | "." | "*")))))
    })
}

/// Any lock word among PostgreSQL's tokens, wherever it stands: `LOCK`, or `FOR` before a lock strength.
/// For a PL/pgSQL body, whose statements the SQL parser does not read.
fn lock_words(words: &[String]) -> bool {
    words.iter().enumerate().any(|(i, word)| {
        word == "lock"
            || (word == "for"
                && matches!(
                    words.get(i + 1).map(String::as_str),
                    Some("update" | "share" | "no" | "key")
                ))
    })
}

/// SQL the guard does not model, by PostgreSQL's own tokens: a `U&` name or string, `UESCAPE`, an `E''`
/// or dollar-quoted constant, or a carriage return. Plain SQL never needs them, so a statement that locks
/// and uses one is refused instead of read.
fn not_plain(sql: &str, tokens: &[(i32, String)]) -> bool {
    sql.contains('\r')
        || tokens.iter().any(|(kind, word)| {
            [Token::Uident, Token::Usconst, Token::Uescape]
                .iter()
                .any(|token| *kind == *token as i32)
                || (*kind == Token::Sconst as i32 && (word.starts_with('e') || word.starts_with('$')))
        })
}

/// What a statement's parse tree holds.
#[derive(Default)]
struct Found {
    lock: bool,
    guarded: bool,
    /// An alias (of a table, a subquery or a function) spelled as a table of the review order.
    alias_guarded: bool,
}

impl Found {
    /// Every node of the tree: a `LockingClause` or `LockStmt` node, and every relation (`RangeVar`,
    /// tagged as a node or held by a field such as `UPDATE`'s target).
    fn walk(&mut self, value: &Value) {
        match value {
            Value::Object(map) => {
                if map.contains_key("LockingClause") || map.contains_key("LockStmt") {
                    self.lock = true;
                }
                if let Some(alias) = map.get("aliasname").and_then(Value::as_str) {
                    self.alias_guarded |= GUARDED.contains(&alias.to_ascii_lowercase().as_str());
                }
                if map.contains_key("relname") && map.contains_key("inh") {
                    let name = |key: &str| map.get(key).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                    self.guarded |= GUARDED.contains(&name("relname").as_str());
                }
                map.values().for_each(|value| self.walk(value));
            }
            Value::Array(items) => items.iter().for_each(|value| self.walk(value)),
            _ => {}
        }
    }
}

/// A literal as `AUDITED` lists it: the text the program sees, with each SQL comment cut out as
/// PostgreSQL's scanner finds them, double quotes dropped, lower case, one space between words.
fn normalize(text: &str) -> String {
    let mut sql = text.to_string();
    if let Ok(scanned) = pg_query::scan(text) {
        for token in scanned.tokens.iter().rev().filter(|token| is_comment(token.token)) {
            sql.replace_range(token.start as usize..token.end as usize, " ");
        }
    }
    let sql = sql.replace('"', "").to_ascii_lowercase();
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first audited exception for this exact statement in this file that no other literal used yet: a
/// statement that appears twice needs two entries.
fn audited_lock(file: &str, sql: &str, used: &BTreeSet<usize>) -> Option<usize> {
    AUDITED
        .iter()
        .enumerate()
        .position(|(i, (audited_file, audited_sql))| !used.contains(&i) && file == *audited_file && sql == *audited_sql)
}

#[test]
fn every_review_order_lock_goes_through_the_lock_primitive() -> anyhow::Result<()> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate lives under server/crates");
    let scan = Scan::new()?;
    let mut violations = Vec::new();
    let mut audited = BTreeSet::new();
    for entry in fs::read_dir(crates)? {
        let krate = entry?.path();
        for dir in SOURCE_DIRS.iter().map(|dir| krate.join(dir)) {
            if dir.is_dir() {
                scan.walk(crates, &dir, &mut violations, &mut audited)?;
            }
        }
    }
    violations.sort();
    assert!(
        violations.is_empty(),
        "Take these locks through lock_set.rs (a plan in review_locks.rs), or audit the statement:\n{}",
        violations.join("\n")
    );
    let stale: Vec<_> = AUDITED
        .iter()
        .enumerate()
        .filter(|(i, _)| !audited.contains(i))
        .collect();
    assert!(stale.is_empty(), "Remove stale review lock exceptions: {stale:?}");
    Ok(())
}

#[test]
fn the_scan_reads_the_examples_as_the_blob_claims_scan_does() {
    assert_eq!(SOURCE_DIRS, ["src", "examples"]);
}

/// Every probe as a Rust literal of a source file.
fn literals(probes: &[&str]) -> String {
    probes.iter().map(|probe| format!("let _ = {probe:?};\n")).collect()
}

#[test]
fn a_lock_clause_beside_a_guarded_table_anywhere_in_the_literal_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        r#"SELECT d.id FROM "document" d
            FOR
            NO KEY UPDATE OF d"#,
        "select id from candidate_row for share",
        "select id from imaging_import for key share",
        "select r.id from review_item r join job s on s.id = r.ref_id for update of r",
        // locks the joined job row only, but names review_item: reviewed, never guessed
        "select s.id from review_item r join job s on s.id = r.ref_id for update of s",
        "select id from only document where id = $1 for update",
        // PostgreSQL 17 locks `document` through a derived table without an alias
        "select id from (select id from document) for update",
        // a scalar subquery read inside a derived table
        "select q.id from (select p.id, (select id from document limit 1) as sample from profile p) q for update of q",
        // a backslash-escaped quote inside an E'' string ends nothing
        r"select id from document where filename = E'it\'s' for update",
        "select id from document where filename = 'it''s (x' for update",
        // outside E'' a backslash escapes nothing: the constant ends at its second quote
        r"select id from note where body = 'a\' union select id from document for update",
        // an unclosed quote leaves the rest in view
        "select id from note where body = 'a for update union select id from document",
        "select id from document where id = $1 for {mode}",
        "with ids as (select id from document) select id from profile for update",
        "select profile_id from source where id = $1 for share",
        "select id from genome_dataset where id = $1 for update",
        "select id from imaging_study where report_document_id = $1 order by id for update",
        "lock table document in share mode",
        // after a comma of the FROM list, with its schema
        "select j.id from job j, public.document d where d.id = j.id for update of j",
        // in a nested join
        "select j.id from job j join (note n join document d on d.id = n.id) on j.id = n.id for update of j",
        "lock table job, public.document in share mode",
        // `TABLE` is optional
        "lock document in share mode",
        "lock only public.document in share mode",
        "select 1; lock document",
        // a quoted alias that spells a keyword is a name
        r#"select j.id from job as "where", document as d for update of d"#,
        r#"select j.id from job "for", document d for update of d"#,
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    Ok(())
}

#[test]
fn a_lock_clause_in_sql_built_from_pieces_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    // The pieces seal.rs and lifecycle.rs used to build: a clause alone, or a statement with a hole.
    let source = r#"
        let lock_rows = if lock { " for update" } else { "" };
        let lock_docs = " for update of d";
        let row = format!("select * from {t} where id = $1 for update");
        let listed = format!("select n.id from note n, {t} x where x.id = n.id for update of n");
        let alias = format!("select n.id from note n join {t} x on x.id = n.id for update of {alias}");
        let ok = "select id from job where state = 'queued' order by id limit 1 for update skip locked";
        let columns = format!("select {cols}, {more} from note where id = $1 for update");
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3, 4, 5, 6, 8], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| why.contains("fragment")), "{found:#?}");
    Ok(())
}

#[test]
fn a_piece_anywhere_in_a_locking_statement_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    // A piece parses as a name: an alias, a boolean column, a column list, a lock strength. What the
    // program puts there is unknown SQL, so each fails until its exact text is reviewed.
    let probes = [
        "select id from job {join} where id = $1 for update",
        "select id from job where {cond} for update",
        "select id from document {where_clause} for {mode}",
        "select id from job where id = $1 for {mode}",
        "select {note_cols} from note where id = $1 for update",
        "select p.id from profile p join profile_grant g on g.profile_id = p.id for {profile_lock} of p for share of g",
        "lock table {table} in share mode",
    ];
    let found = scan.source_locks(&literals(&probes));
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, (1..=probes.len()).collect::<Vec<_>>(), "missed: {found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == PIECE), "{found:#?}");
    Ok(())
}

#[test]
fn sql_the_parser_reads_as_a_string_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "DO $$ begin perform 1 from document for update; end $$",
        "do 'begin perform 1 from document for update; end'",
        "create function f() returns void language plpgsql as $$ begin perform id from document for update; end $$",
        "CREATE OR REPLACE PROCEDURE p() LANGUAGE sql AS 'select id from document for update'",
        "select 1; execute 'select id from document for update'",
        "do $$ begin execute 'select id from document for update'; end $$",
        // a body that `format!` fills in, or one held in a piece, is out of view
        "do {body}",
        "do $f$ begin perform id from {t} for update; end $f$",
        // E'' with an escaped quote, and a body the scanner reads but no parser does
        "do E'begin perform id from document where x = \\'a\\' for share; end'",
    ];
    let found = scan.source_locks(&literals(&probes));
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, (1..=probes.len()).collect::<Vec<_>>(), "missed: {found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == BODY), "{found:#?}");
    // Words in a message are none of those, and a body that locks nothing passes (a test's function).
    let passes = [
        "Do not share this link",
        "create a profile for the function",
        "could not execute the job",
        "could not execute the job {id}",
        "create function public.oh_t(char, char) returns boolean language sql as $f$ select true $f$",
        "do $$ begin perform 1; end $$",
    ];
    let found = scan.source_locks(&literals(&passes));
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

#[test]
fn literals_a_concat_joins_are_scanned_joined() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = concat!("select id from document ", "for update");
        let b = concat!(
            "select id from document where id = $1 for ",
            "share"
        );
        let ok = concat!("select id from job for ", "update skip locked");
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../data/x.yaml");
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == LOCKED_GUARDED), "{found:#?}");
    Ok(())
}

/// A body after another statement of the same literal runs as well: the scan reads every statement,
/// not only the first.
#[test]
fn a_body_after_another_statement_of_the_literal_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "select 1; do $$ begin perform id from document for update; end $$",
        "select 1; create function f() returns void language plpgsql as $$ begin perform 1 from profile for update; end $$",
        "select 1; CREATE OR REPLACE PROCEDURE p() LANGUAGE sql AS 'select id from review_item for share'",
    ];
    let found = scan.source_locks(&literals(&probes));
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, (1..=probes.len()).collect::<Vec<_>>(), "missed: {found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == BODY), "{found:#?}");
    Ok(())
}

/// A `concat!` argument that is no literal of the call (a constant, a macro, a literal nested in one) is
/// a piece the scan cannot read: around a lock clause it fails, and the literals around it are still
/// read joined for the advisory keys.
#[test]
fn a_concat_argument_that_is_no_literal_fails_closed() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = concat!("select id from document for ", MODE);
        let b = concat!("select id from document for ", stringify!(update));
        let c = concat!("select id from document where id = $1 for ", concat!("upd", "ate"));
        let ok = concat!(env!("CARGO_MANIFEST_DIR"), "/../data/x.yaml", MORE);
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3, 4], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == PIECE), "{found:#?}");
    let source = r#"
        let a = concat!("ownhealth.", "blob:", "{}");
        let b = concat!("ownhealth.", BETWEEN, "mail_move");
        let c = concat!("pg_advisory_xact_lock(hashtext('ownhealth.blob", "_copy'))");
        let ok = concat!("ownhealth.", "import.staging:");
    "#;
    let keys: Vec<_> = scan.advisory_keys(source);
    assert_eq!(
        keys,
        [
            (2, "ownhealth.blob:"),
            (3, "ownhealth.mail_move"),
            (4, "ownhealth.blob_copy")
        ],
        "{keys:#?}"
    );
    Ok(())
}

#[test]
fn a_query_builder_needs_review() -> anyhow::Result<()> {
    let source = "
        let mut q = sqlx::QueryBuilder::new(\"select id from document where id in (\");
        let named = \"QueryBuilder in a literal builds nothing\";
        // QueryBuilder in a comment builds nothing either
    ";
    assert_eq!(builders(&read_source(source)?), [2]);
    assert!(
        BUILDERS.is_empty(),
        "a new QueryBuilder needs its reason here: {BUILDERS:?}"
    );
    Ok(())
}

#[test]
fn a_lock_without_table_in_text_the_scanner_cannot_cut_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "lock document in share mode; select 'unclosed",
        "select 1; LOCK public.document, job IN ACCESS EXCLUSIVE MODE; select 'unclosed",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == UNPARSED), "{found:#?}");
    Ok(())
}

#[test]
fn locks_of_other_tables_and_lock_words_in_comments_pass() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        // "select id from document for update" in a comment is not a lock
        /* select id from review_item for share */
        let _ = "select id from note where id = any($1) order by id for update";
        let _ = "select i.source_id from source_item i order by i.source_id for update of i";
        let _ = "select id from family_ancestor_document where id = any($1) for update";
        let _ = "select id from document where id = $1";
        let _ = "select household_id from profile where id = $1 for key share";
        // a table name inside a plain string constant names no relation
        let _ = "select id from job where kind <> 'source.poll' and note = 'document for update' for update skip locked";
        let _ = "lock table only wearable_sample in access share mode";
        // a column with a guarded name is no relation
        let _ = "select j.source, j.document from job j where j.id = $1 for update";
        let _ = "select x from generate_series(1, 3) g, job j where j.id = x for update of j";
        // a relation after the lock clause is not locked by it
        let _ = "select id from job for update skip locked";
        // a nested comment ends where its nesting closes
        /* outer /* inner */ "select id from document for update" */
        // `lock` in prose is no statement
        let _ = "the job could not lock document rows";
    "#;
    let found = scan.source_locks(source);
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

#[test]
fn an_advisory_key_of_the_lock_order_outside_the_primitive_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        // "ownhealth.blob:" in a comment is not a lock
        let _ = format!("ownhealth.blob:{}:{}", profile.simple(), sha);
        let _ = "select pg_advisory_xact_lock(hashtext('ownhealth.blob_copy'))";
        let _ = format!("ownhealth:exports:{kind}:{profile}");
        let _ = "select pg_advisory_xact_lock(hashtext('ownhealth.mail_move'), hashtext($1))";
        let _ = "ownhealth.import.staging:";
    "#;
    let keys: Vec<_> = scan.advisory_keys(source).into_iter().map(|(_, key)| key).collect();
    assert_eq!(
        keys,
        [
            "ownhealth.blob:",
            "ownhealth.blob_copy",
            "ownhealth:exports:",
            "ownhealth.mail_move"
        ]
    );
    Ok(())
}

#[test]
fn an_audited_lock_with_another_lock_in_its_statement_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let (file, audited) = AUDITED
        .iter()
        .find(|(_, statement)| statement.ends_with("for update of t"))
        .expect("the transfer's own row lock is audited");
    let found = scan.source_locks(&literals(&[audited]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(audited_lock(file, &found[0].1, &BTreeSet::new()).is_some(), "{found:?}");
    // The same statement with a review item locked in a scalar subquery is another statement.
    let widened = audited.replacen(
        "select t.*,",
        "select (select id from review_item where document_id = $1 for update) as item, t.*,",
        1,
    );
    let found = scan.source_locks(&literals(&[&widened]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(audited_lock(file, &found[0].1, &BTreeSet::new()), None, "{found:?}");
    Ok(())
}

#[test]
fn comments_schema_prefixes_and_escaped_keys_hide_no_lock() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    // Valid PostgreSQL 17 lock statements: a comment inside the lock clause, nested or to the end of
    // its line, and a `--` inside a string constant that starts no comment.
    let probes = [
        "select id from document where id = $1 for /* lock */ update",
        "select id from document where id = $1 for /* a /* nested */ note */ no key update",
        "select id from document where id = $1 for -- the lock\n update",
        "select id from note where body = '--' or id in (select id from document) for update",
        "select id from note where body = E'\\'--' or id in (select id from document) for update",
        // an unclosed block comment leaves the rest in view
        "select id from document where id = $1 for share /* no end",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    // A lock clause that only a comment holds is no lock.
    let commented = [
        "select id from document where id = $1 -- for update",
        "select id from document where id = $1 /* for update */",
    ];
    let found = scan.source_locks(&literals(&commented));
    assert!(found.is_empty(), "{found:#?}");
    // A schema prefix before a piece `format!` fills in is still a hole.
    let source = r#"
        let a = format!("select id from public.{table} where id = $1 for update");
        let b = format!("select n.id from note n join public . {t} x on x.id = n.id for update of n");
        let ok = "select id from public.job where id = $1 for update skip locked";
    "#;
    let lines: Vec<_> = scan.source_locks(source).iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3]);
    // Advisory keys are matched in the decoded literal.
    let source = r#"
        let a = "select pg_advisory_xact_lock(hashtext('ownhealth.\x62lob:' || $1))";
        let b = "ownhealth\u{2e}mail_move";
        let c = "ownhealth.import.staging:";
    "#;
    let keys: Vec<_> = scan.advisory_keys(source).into_iter().map(|(_, key)| key).collect();
    assert_eq!(keys, ["ownhealth.blob:", "ownhealth.mail_move"]);
    Ok(())
}

/// A line continuation joins the lines as the program sees them, with nothing between them.
#[test]
fn a_line_continuation_joins_its_lines_without_a_space() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = "let _ = \"select id from docu\\\n            ment for update\";\n";
    let found = scan.source_locks(source);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].1, "select id from document for update");
    assert_eq!(found[0].2, LOCKED_GUARDED);
    Ok(())
}

#[test]
fn a_schema_qualified_piece_after_a_comma_is_a_fragment() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = format!("select j.id from job j, public.{table} d for update");
        let b = format!("select j.id from job j, public . {table} d where d.id = j.id for update of j");
        let c = format!("select j.id from job j, ({table}) d for update of j");
        let d = format!("select j.id, {cols} from job j, public.note n for update of j");
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3, 4, 5], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| why.contains("fragment")), "{found:#?}");
    Ok(())
}

#[test]
fn the_shapes_the_hand_tokenizer_missed_fail() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    // Each is valid PostgreSQL 17 that locks `document`, or a table beside it.
    let probes = [
        // LOCK without TABLE
        "LOCK document IN SHARE MODE",
        "LOCK ONLY document IN ACCESS EXCLUSIVE MODE",
        // TABLE x, alone, after a set operation and in a derived table
        "WITH j AS (SELECT id FROM job) TABLE document FOR UPDATE",
        "SELECT id FROM job UNION ALL TABLE document FOR UPDATE",
        "select d.id from (TABLE document FOR UPDATE) d",
        // quoted identifiers that hold a quote or a brace
        r#"SELECT j.id FROM job j JOIN (SELECT id AS "a'" FROM document) "b'" ON true FOR UPDATE"#,
        r#"SELECT j.id FROM job j JOIN (SELECT id AS "a{" FROM document) "b}" ON true FOR UPDATE"#,
        // a quoted keyword as an alias
        r#"select "where".id from document "where" for update"#,
        r#"select w.id from job w join document "where" on true for update of w"#,
        // dollar-quoted constants that hold comment openers
        "SELECT j.id FROM job j, (SELECT $$ /* $$ AS a, id FROM document WHERE '' = $$ */ $$) d FOR UPDATE",
        "SELECT j.id FROM job j, (SELECT $$ -- $$ AS a, id FROM document\n) d FOR UPDATE",
        // keywords as aliases and columns of a FROM list
        "SELECT j.id FROM job AS set, document d FOR UPDATE",
        "SELECT j.id FROM job j JOIN note n ON n.offset = j.offset, document d FOR UPDATE",
        // a lock strength `format!` fills in after NO KEY or KEY
        "select id from document for no key {mode}",
        "select id from document for key {mode}",
        // the same, with a comment before the piece
        "select id from document for /* row lock */ {mode}",
        "select id from document for /* a /* nested */ note */ {mode}",
        "select id from document for -- row lock\n {mode}",
        "select id from document for no /* c */ key {mode}",
        // a locking subquery under DELETE ... USING and UPDATE ... FROM
        "delete from job using (select id from document for update) d where d.id = job.id",
        "update job set state = 'done' from (select id from document for share) d where d.id = job.id",
    ];
    let found = scan.source_locks(&literals(&probes));
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, (1..=probes.len()).collect::<Vec<_>>(), "missed: {found:#?}");
    // A tab before a line break of a Rust literal leaves the break, so the `--` comment ends there.
    let source = "let _ = \"select id from job -- note\\t\n, document\nfor update\";\n";
    assert_eq!(scan.source_locks(source).len(), 1, "{source}");
    // A raw string with four hashes holds its quoted identifiers.
    let source =
        r#####"let _ = r####"select d.id from "document" d where exists (select 1 from job) for update"####;"#####;
    let found = scan.source_locks(source);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].2, LOCKED_GUARDED);
    Ok(())
}

#[test]
fn sql_text_in_constants_and_comments_is_no_relation() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "select id from job where note = 'select id from document for update' for update skip locked",
        "select id from job /* join document d on true */ for update skip locked",
        "select id from job -- , document\n for update skip locked",
        "select id from job where note = 'lock document in share mode'",
        // a column named like a guarded table
        r#"select "document" from job for update"#,
        // messages: a piece after FOR, LOCK as a verb, a quote the scanner cannot close
        "no text for {key} in {lang}",
        "lock the profiles",
        "the hook's lock is poisoned",
        "update document set filename = $2 where id = $1",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

#[test]
fn a_lock_clause_postgres_cannot_parse_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "select id frm job for update",
        "select id from job for update of",
        // the scanner cannot close the quote
        "select id from job where note = 'a for update",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    assert!(found.iter().all(|(_, _, why)| *why == UNPARSED), "{found:#?}");
    Ok(())
}

#[test]
fn literals_are_read_as_the_compiler_reads_them() {
    let source = r####"
        // "in a comment" is no literal
        /* "nested /* "comment" */ still out" */
        let a = 'x'; let b = '\''; let c: &'static str = "one";
        let d = r##"two "#" quotes"##;
        let e = br"three";
        let f = "tab\there\
                 joined";
        let r#type = "four";
    "####;
    let texts: Vec<_> = read_source(source)
        .expect("the probe is Rust")
        .literals
        .into_iter()
        .map(|literal| literal.text)
        .collect();
    assert_eq!(texts, ["one", "two \"#\" quotes", "three", "tab\therejoined", "four"]);
}

/// The shapes the hand lexer of round 13 read differently from rustc and PostgreSQL. Each is read by
/// the compiler's own literal decoder (`syn`) and PostgreSQL's own scanner and parser.
#[test]
fn rust_escapes_and_postgres_lexing_are_read_by_their_own_parsers() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    // `\u{7_5}` is `u`: an underscore may separate the digits of a Unicode escape.
    let source = r#"
        let a = "select id from doc\u{7_5}ment where id = $1 for update";
        let b = "select id from doc\u{75}ment where id = $1 for update";
        let c = "select id from doc\u{0_0_7_5}ment where id = $1 for update";
    "#;
    let found = scan.source_locks(source);
    assert_eq!(found.len(), 3, "{found:#?}");
    assert!(
        found
            .iter()
            .all(|(_, sql, why)| sql.contains("document") && *why == LOCKED_GUARDED),
        "{found:#?}"
    );
    // A `--` comment ends at a carriage return as at a line feed; a lock clause after either is live.
    let source = r#"
        let cr = "select id from document where id = $1 -- note\x0dfor update";
        let lf = "select id from document where id = $1 -- note\nfor update";
        let crlf = "select id from document where id = $1 -- note\r\nfor update";
        let commented = "select id from document where id = $1 -- note for update";
    "#;
    let found = scan.source_locks(source);
    let reasons: Vec<_> = found.iter().map(|(line, _, why)| (*line, *why)).collect();
    assert_eq!(
        reasons,
        [(2, NOT_PLAIN), (3, LOCKED_GUARDED), (4, NOT_PLAIN)],
        "{found:#?}"
    );
    // `U&"..."` is a quoted name with Unicode escapes: the relation `document`.
    let probes = [
        r#"select id from U&"document" where id = $1 for update"#,
        r#"select id from U&"d\006Fcument" where id = $1 for update"#,
        r#"select id from u&"d!006Fcument" uescape '!' where id = $1 for update"#,
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    assert!(found.iter().all(|(.., why)| *why == NOT_PLAIN), "{found:#?}");
    // `IS [NOT] DISTINCT FROM document` compares a row value. The alias that spells `document` is the
    // trap, and it is refused whatever the parse: write it with another alias.
    let aliased = [
        "select id from job as document where null is distinct from document for update",
        "select id from job as document where null is not distinct from document for update",
    ];
    let found = scan.source_locks(&literals(&aliased));
    assert_eq!(found.len(), aliased.len(), "missed: {found:#?}");
    assert!(found.iter().all(|(.., why)| *why == NOT_PLAIN), "{found:#?}");
    // With a plain alias it is plain SQL: `job` alone is locked.
    let passes = ["select id from job as j where null is distinct from j.id for update"];
    let found = scan.source_locks(&literals(&passes));
    assert!(found.is_empty(), "{found:#?}");
    // ... while a real `FROM document` beside it stays guarded.
    let fails = ["select j.id from job j, document where null is distinct from document for update of j"];
    assert_eq!(scan.source_locks(&literals(&fails)).len(), 1);
    Ok(())
}

/// A call past the one door (the lock tests' own acquisition) fails in a crate's `src`, in code only.
#[test]
fn a_call_past_the_one_door_needs_review() -> anyhow::Result<()> {
    let source = "
        let held = set.acquire_unplanned(&mut tx).await?;
        // set.acquire_unplanned(&mut tx) in a comment calls nothing
        let named = \"acquire_unplanned\";
    ";
    let calls = forbidden_calls(&read_source(source)?);
    assert_eq!(calls, [(2, "acquire_unplanned")]);
    Ok(())
}

/// A literal nested in a `concat!` argument that is no literal is still read on its own.
#[test]
fn a_literal_inside_a_concat_argument_is_read_alone() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = concat!(MODE, wrap!("select id from document for update"));
        let b = concat!(X, concat!("ownhealth.blob:", "{}"));
    "#;
    let found = scan.source_locks(source);
    assert!(
        found
            .iter()
            .any(|(_, sql, why)| sql == "select id from document for update" && *why == LOCKED_GUARDED),
        "{found:#?}"
    );
    assert_eq!(scan.advisory_keys(source), [(3, "ownhealth.blob:")]);
    Ok(())
}

/// The fail-closed rule: a statement that locks and uses SQL the guard does not model is refused, on
/// any table, with a message to write it plainly. Production SQL never needs these.
#[test]
fn a_lock_in_sql_that_is_not_plain_is_refused() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        // escape strings and dollar quotes, even around another table
        "select id from job where note = E'document\\' for update' for update skip locked",
        "select id from job where note = $$ from document $$ for update skip locked",
        "select id from job where note = $tag$ ' from document $tag$ for update skip locked",
        // Unicode-quoted names and strings, with or without UESCAPE
        r#"select id from U&"job" for update"#,
        r#"select id from job where note = U&'x' for update"#,
        r#"select id from u&"jo!0062" uescape '!' for update"#,
        // a carriage return anywhere in a locking statement
        "select id from job\rfor update",
        // an alias spelled as a table of the order
        "select document.id from job document for update",
        "select r.id from (select id from job) review_item, job r for update of r",
        // on a function too: the rule is the spelling, whatever the alias names
        "select x from generate_series(1, 3) source, job j where j.id = x for update of j",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    assert!(found.iter().all(|(.., why)| *why == NOT_PLAIN), "{found:#?}");
    // The same constructs in a statement that locks nothing are not the guard's business.
    let passes = [
        "select id from job where note = E'a\\'b'",
        "select $$ for update $$ from job",
        r#"select id from U&"job""#,
        "select document.id from job document",
    ];
    let found = scan.source_locks(&literals(&passes));
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

/// A body the guard cannot read plainly fails closed: an escape string body (whatever its escapes
/// spell), and a PL/pgSQL body with any lock word. A body without lock words passes.
#[test]
fn a_body_the_guard_cannot_read_plainly_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = r"DO E'BEGIN PERFORM id FROM document FOR \x75pdate; END;'";
        let b = r"DO E'BEGIN PERFORM id FROM document FOR UPDATE; END;'";
        let c = "DO $$ BEGIN LOCK TABLE document IN SHARE MODE; END; $$";
        let d = "do $$ begin lock job; end $$";
        let e = "DO U&'BEGIN PERFORM id FROM document FOR UPDATE; END;'";
        let f = "do $a$ begin execute $b$ select id from document for update $b$; end $a$";
        let ok = "DO $$ BEGIN PERFORM 1; END; $$";
    "#;
    let found = scan.source_locks(source);
    let reasons: Vec<_> = found.iter().map(|(line, _, why)| (*line, *why)).collect();
    assert_eq!(
        reasons,
        [(2, BODY), (3, BODY), (4, BODY), (5, BODY), (6, BODY), (7, BODY)],
        "{found:#?}"
    );
    Ok(())
}
