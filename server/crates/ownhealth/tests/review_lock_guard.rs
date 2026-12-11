//! Every lock of the review lock order is taken in `ownhealth-core/src/lock_set.rs`, through its
//! plans and sets, and nowhere else. This scan reads every string literal of every crate's `src` (code
//! and comments apart), cuts the SQL into tokens as PostgreSQL reads it, and fails on:
//!
//! - a relation of the order's tables (`GUARDED`) that a lock clause locks: a relation after `FROM`,
//!   `JOIN` or a comma of a `FROM` list, at any depth (a join, a derived table, a subquery, a CTE), with
//!   a row lock clause after it (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, or
//!   `FOR {mode}` after a `SELECT`), or named by `LOCK TABLE`. The scan does not work out which relation
//!   a clause locks: every relation before it counts, so no alias, `OF` list or nesting hides one;
//! - a literal with a lock clause that is no whole statement: without `FROM` or `LOCK TABLE`, with a
//!   `{...}` piece that `format!` fills in as a relation (`public.{table}` too) or in an `OF` list, or with
//!   a quote it cannot close. SQL built from fragments cannot be checked, so it fails until reviewed;
//! - the key of a blob, export, blob copy or mail-move advisory lock in any literal.
//!
//! The tokens come from the literal as the program sees it (Rust escapes decoded), without SQL comments
//! (as PostgreSQL cuts them, nested), string constants (`''` inside a string, backslash escapes only in
//! `E''`, dollar-quoted bodies with any tag PostgreSQL accepts) and the quotes of quoted identifiers, all
//! read in one pass as PostgreSQL's lexer reads them (`lex`). So `for /* x */ update`, a `--` comment inside a lock
//! clause, a table name inside a constant and an escaped advisory key are all read right. Test modules
//! in their own files (`tests.rs`, `tests/`) are skipped: their gates lock rows on purpose.
//!
//! Out of scope: SQL split across several literals and joined by the program (`concat!`, `format!`
//! arguments that are themselves SQL, `QueryBuilder::push`). Each literal is scanned alone, so a lock
//! clause or a key built from two literals is not seen; a literal that ends in a lock clause with no
//! `FROM`, or that holds a `{...}` piece where a relation or a lock goes, still fails as a fragment. The
//! runtime order check (`LockSet::acquire` in a debug build) covers what goes through the primitive.
//!
//! A lock that must stay outside the primitive is listed in `AUDITED`, as the scan normalizes the whole
//! literal, with the reason it keeps the order. A literal must match its entry exactly, so a lock added
//! to it needs its own review. The order of calls into `lock_set.rs` is checked as the code runs: a debug
//! build refuses a lock that ranks below one its transaction holds (`LockSet::acquire`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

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

/// The only file that takes these locks.
const PRIMITIVE: &str = "ownhealth-core/src/lock_set.rs";

struct Scan {
    literals: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            // Skip comments and character literals before looking at ordinary and raw strings. A raw
            // string's opener is matched here; its end, the quote with as many `#` as the opener, is
            // found in `literals_in`.
            literals: Regex::new(
                r#"(?s)//[^\n]*|/\*.*?\*/|b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|(?P<raw>r(?P<hashes>#*)")|(?P<sql>"(?:\\.|[^"\\])*")"#,
            )?,
        })
    }

    /// The string literals of `source`, each with its byte offset. A block comment ends where its
    /// nesting closes, as Rust reads it, so a literal inside a nested comment is no literal.
    fn literals_in<'s>(&self, source: &'s str) -> Vec<(usize, &'s str)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(token) = self.literals.captures_at(source, at) {
            let whole = token.get(0).expect("a match has its whole text");
            if let Some(opener) = token.name("raw") {
                let hashes = token.name("hashes").map_or("", |h| h.as_str());
                let closer = format!("\"{hashes}");
                // an unclosed raw string runs to the end of the file, as in an unclosed quote
                let end = source[opener.end()..]
                    .find(&closer)
                    .map_or(source.len(), |at| opener.end() + at + closer.len());
                out.push((opener.start(), &source[opener.start()..end]));
                at = end;
            } else if let Some(literal) = token.name("sql") {
                out.push((literal.start(), literal.as_str()));
                at = whole.end();
            } else if whole.as_str().starts_with("/*") {
                at = block_comment_end(source, whole.start());
            } else {
                at = whole.end();
            }
        }
        out
    }

    /// Why a literal's lock needs review, if it does.
    fn verdict(&self, literal: &str) -> Option<&'static str> {
        let lexed = lex(&literal_text(literal));
        let closed = lexed.closed;
        let statement = Statement::parse(&tokens(&squeeze(&lexed.code)));
        if statement.locks.is_empty() && !statement.lock_table {
            return None;
        }
        // A `LOCK TABLE` locks every relation it names; a row lock clause, the relations before it.
        let locked = |at: usize| statement.lock_table || statement.locks.iter().any(|lock| lock.at > at);
        let locked_kind = |kind: Relation| {
            statement
                .relations
                .iter()
                .any(|(at, relation)| *relation == kind && locked(*at))
        };
        if locked_kind(Relation::Guarded) {
            Some("names a table of the review order")
        } else if !closed
            || !(statement.from || statement.lock_table)
            || statement.locks.iter().any(|lock| lock.hole_in_of)
            || locked_kind(Relation::Hole)
        {
            Some("is a fragment of SQL the scan cannot check")
        } else {
            None
        }
    }

    /// The literals of `source` whose lock needs review, normalized, with their line.
    fn source_locks(&self, source: &str) -> Vec<(usize, String, &'static str)> {
        self.literals_in(source)
            .into_iter()
            .filter_map(|(start, literal)| {
                let why = self.verdict(literal)?;
                Some((line_of(source, start), normalize(literal), why))
            })
            .collect()
    }

    /// The lines of string literals that name an advisory lock key of the review order.
    fn advisory_keys(&self, source: &str) -> Vec<(usize, &'static str)> {
        self.literals_in(source)
            .into_iter()
            .filter_map(|(start, literal)| {
                let text = normalize(literal);
                let key = ADVISORY_KEYS.iter().find(|key| text.contains(**key))?;
                Some((line_of(source, start), *key))
            })
            .collect()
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
                let source = fs::read_to_string(&path)?;
                for (line, key) in self.advisory_keys(&source) {
                    violations.push(format!("{name}:{line}: the {key} advisory lock"));
                }
                for (line, sql, why) in self.source_locks(&source) {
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

/// The byte offset just past the Rust block comment that starts at `start`, with its nested comments;
/// the end of `source` when it never closes.
fn block_comment_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let (mut depth, mut i) = (0usize, start);
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'/', b'*') => {
                depth += 1;
                i += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    source.len()
}

/// The text a Rust literal holds, as the program sees it.
fn literal_text(literal: &str) -> String {
    let raw = literal.starts_with('r');
    let body = literal.trim_start_matches(['r', '#']).trim_end_matches('#');
    let body = body.strip_prefix('"').and_then(|b| b.strip_suffix('"')).unwrap_or(body);
    if raw { body.to_string() } else { unescape(body) }
}

/// Lower case, one space between words.
fn squeeze(sql: &str) -> String {
    sql.to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A literal as the scan audits it: the text the program sees, without SQL comments (each becomes a
/// space, as PostgreSQL reads it), lower case, one space between words. String constants stay as they
/// are, and a quoted identifier keeps its quotes, so it is a name and never a keyword.
fn decode(literal: &str) -> String {
    squeeze(&lex(&literal_text(literal)).kept)
}

/// A literal as the scan reports and audits it: [`decode`] without double quotes, so a quoted
/// identifier reads as its name.
fn normalize(literal: &str) -> String {
    decode(literal).replace('"', "")
}

/// The string a Rust (non-raw) literal holds. A line break stays one, since it ends a `--` comment. A
/// line continuation drops the break and the leading whitespace of the next line, as Rust does, so it
/// joins the two lines with nothing between them. A tab or a NUL becomes a space.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'r') => out.push('\n'),
            Some('t' | '0') => out.push(' '),
            Some('\n') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                out.push(u8::from_str_radix(&hex, 16).map_or(' ', char::from));
            }
            Some('u') => {
                let code: String = chars.by_ref().take_while(|c| *c != '}').filter(|c| *c != '{').collect();
                out.push(
                    u32::from_str_radix(&code, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or(' '),
                );
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// One SQL text as the lock scan reads it, lexed in a single pass as PostgreSQL 17 lexes it
/// (`src/backend/parser/scan.l`, `standard_conforming_strings` on), so comments, string constants,
/// dollar quotes and quoted identifiers never disagree about where one of them starts.
struct Lexed {
    /// The text with each comment cut to a space: what the audit list and the advisory-key scan match.
    kept: String,
    /// The same with each string constant (`'...'`, `E'...'`, `$$...$$`, `$tag$...$tag$`) cut down to
    /// `''`: what the lock classification reads, so no constant hides SQL or shows a lock clause.
    code: String,
    /// False when a quote, a dollar quote or a block comment never closes. The rest of the text then
    /// stays in view in both, so nothing hides SQL, and the literal is no whole statement.
    closed: bool,
}

/// PostgreSQL's `ident_start`: a letter, `_`, or any non-ASCII character.
fn ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

/// PostgreSQL's `ident_cont`: an identifier goes on through digits and `$`, so no dollar quote starts
/// inside one (`a$x$` is a name).
fn ident_cont(c: char) -> bool {
    ident_start(c) || c.is_ascii_digit() || c == '$'
}

/// The length of the dollar-quote delimiter `chars` starts with (`$$`, or `$tag$` with PostgreSQL's
/// `dolq_start` then `dolq_cont` characters: letters, `_` and non-ASCII, then digits too), if any. A
/// parameter (`$1`) is none.
fn dollar_delimiter(chars: &[char]) -> Option<usize> {
    if chars.first() != Some(&'$') || chars.get(1).is_some_and(char::is_ascii_digit) {
        return None;
    }
    let tag = chars[1..]
        .iter()
        .take_while(|c| ident_start(**c) || c.is_ascii_digit())
        .count();
    (chars.get(1 + tag) == Some(&'$')).then_some(tag + 2)
}

/// The index of the quote that closes the quoted text opened by `quote` at `start`, with a doubled
/// quote inside, and a backslash escape when `escapes` (an `E''` string).
fn closing_quote(chars: &[char], start: usize, quote: char, escapes: bool) -> Option<usize> {
    let mut j = start + 1;
    loop {
        match chars.get(j) {
            None => return None,
            Some('\\') if escapes => j += 2,
            Some(&q) if q == quote && chars.get(j + 1) == Some(&quote) => j += 2,
            Some(&q) if q == quote => return Some(j),
            Some(_) => j += 1,
        }
    }
}

fn lex(text: &str) -> Lexed {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Lexed {
        kept: String::with_capacity(text.len()),
        code: String::with_capacity(text.len()),
        closed: true,
    };
    let both = |out: &mut Lexed, piece: &[char]| {
        out.kept.extend(piece);
        out.code.extend(piece);
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        // the end of the token that starts at `i`, and whether it is a string constant
        let (end, constant) = if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            out.kept.push(' ');
            out.code.push(' ');
            continue;
        } else if c == '/' && next == Some('*') {
            let (mut depth, mut j) = (1, i + 2);
            while j < chars.len() && depth > 0 {
                if chars[j] == '/' && chars.get(j + 1) == Some(&'*') {
                    depth += 1;
                    j += 2;
                } else if chars[j] == '*' && chars.get(j + 1) == Some(&'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            if depth > 0 {
                (None, false)
            } else {
                out.kept.push(' ');
                out.code.push(' ');
                i = j;
                continue;
            }
        } else if let Some(delimiter) = dollar_delimiter(&chars[i..]) {
            // the body runs to the same delimiter
            let close = (i + delimiter..=chars.len().saturating_sub(delimiter))
                .find(|&j| chars[j..j + delimiter] == chars[i..i + delimiter]);
            (close.map(|j| j + delimiter), true)
        } else if matches!(c, 'e' | 'E') && next == Some('\'') {
            (closing_quote(&chars, i + 1, '\'', true).map(|j| j + 1), true)
        } else if c == '\'' {
            (closing_quote(&chars, i, '\'', false).map(|j| j + 1), true)
        } else if c == '"' {
            (closing_quote(&chars, i, '"', false).map(|j| j + 1), false)
        } else if ident_start(c) {
            let len = chars[i..].iter().take_while(|c| ident_cont(**c)).count();
            (Some(i + len), false)
        } else if c.is_ascii_digit() {
            let len = chars[i..]
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || **c == '_' || **c == '.')
                .count();
            (Some(i + len), false)
        } else if c == '$' {
            // a parameter, or a `$` alone
            let len = 1 + chars[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
            (Some(i + len), false)
        } else {
            (Some(i + 1), false)
        };
        let Some(end) = end else {
            both(&mut out, &chars[i..]);
            out.closed = false;
            break;
        };
        if constant {
            out.kept.extend(&chars[i..end]);
            out.code.push_str("''");
        } else {
            both(&mut out, &chars[i..end]);
        }
        i = end;
    }
    out
}

/// A token of SQL with its comments and string constants gone: a word (a keyword, a name, `$1`), a
/// quoted identifier (a name, never a keyword), a `{...}` piece that `format!` fills in, or one
/// character of punctuation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    Hole,
    Punct(char),
}

fn tokens(code: &str) -> Vec<Token> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut out = Vec::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if c == '"' {
            // up to its closing quote, with `""` for a quote; one never closed runs to the end
            let mut name = String::new();
            while let Some(c) = chars.next() {
                if c == '"' && chars.next_if_eq(&'"').is_none() {
                    break;
                }
                name.push(c);
            }
            out.push(Token::Quoted(name));
        } else if c == '{' {
            // a piece up to its brace; one never closed runs to the end
            while chars.next().is_some_and(|c| c != '}') {}
            out.push(Token::Hole);
        } else if word(c) {
            let mut w = String::from(c);
            while let Some(c) = chars.next_if(|c| word(*c)) {
                w.push(c);
            }
            out.push(Token::Word(w));
        } else {
            out.push(Token::Punct(c));
        }
    }
    out
}

/// What a relation of a statement is: a table of the review order, a piece filled in later, or another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Guarded,
    Hole,
    Other,
}

/// A row lock clause (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, or a mode `FOR
/// {...}` fills in after a `SELECT`), by the index of its `FOR`.
struct Lock {
    at: usize,
    /// A piece in its `OF` list: the rows it locks are not known.
    hole_in_of: bool,
}

/// The relations a statement reads and its lock clauses, by token index. A relation is what follows
/// `FROM`, `JOIN`, a comma of a `FROM` list, or `LOCK TABLE`, past `ONLY` and `LATERAL`: a name, maybe
/// with its schema (a piece anywhere in it makes it a piece), or a piece. A name followed by `(` is a
/// function. A `(` there opens a subquery or a nested join, read the same way at its own depth.
#[derive(Default)]
struct Statement {
    relations: Vec<(usize, Relation)>,
    locks: Vec<Lock>,
    from: bool,
    lock_table: bool,
}

/// The words that end a `FROM` list at their depth.
const LIST_ENDS: &[&str] = &[
    "where",
    "group",
    "having",
    "window",
    "order",
    "limit",
    "offset",
    "fetch",
    "for",
    "union",
    "intersect",
    "except",
    "returning",
    "select",
    "set",
    "values",
    "into",
];

impl Statement {
    fn parse(tokens: &[Token]) -> Statement {
        let word = |i: usize| match tokens.get(i) {
            Some(Token::Word(w)) => Some(w.as_str()),
            _ => None,
        };
        let mut out = Statement::default();
        // per parenthesis depth: whether a comma there separates relations
        let mut in_list = vec![false];
        let mut expect = false;
        let mut i = 0;
        while i < tokens.len() {
            if expect {
                match &tokens[i] {
                    Token::Word(w) if w == "only" || w == "lateral" => {
                        i += 1;
                        continue;
                    }
                    Token::Word(w) if w == "select" || w == "with" || w == "values" => expect = false,
                    Token::Word(_) | Token::Quoted(_) | Token::Hole => {
                        let (end, relation) = relation_at(tokens, i);
                        if let Some(relation) = relation {
                            out.relations.push((i, relation));
                        }
                        expect = false;
                        i = end;
                        continue;
                    }
                    Token::Punct('(') => {
                        in_list.push(true);
                        i += 1;
                        continue;
                    }
                    Token::Punct(_) => expect = false,
                }
            }
            let depth = in_list.len() - 1;
            match &tokens[i] {
                Token::Punct('(') => in_list.push(false),
                Token::Punct(')') if depth > 0 => {
                    in_list.pop();
                }
                Token::Punct(',') if in_list[depth] => expect = true,
                Token::Word(w) => match w.as_str() {
                    "from" | "join" => {
                        out.from |= w == "from";
                        in_list[depth] = true;
                        expect = true;
                    }
                    // `LOCK [TABLE]`: the keyword is optional, so a `LOCK` that starts a statement counts
                    "lock" if word(i + 1) == Some("table") || i == 0 || tokens[i - 1] == Token::Punct(';') => {
                        out.lock_table = true;
                        in_list[depth] = true;
                        expect = true;
                        if word(i + 1) == Some("table") {
                            i += 1;
                        }
                    }
                    "for" => {
                        in_list[depth] = false;
                        if let Some(end) = lock_mode(tokens, i + 1, tokens[..i].contains(&Token::Word("select".into())))
                        {
                            let hole_in_of = word(end) == Some("of") && of_list_has_hole(tokens, end + 1);
                            out.locks.push(Lock { at: i, hole_in_of });
                            i = end;
                            continue;
                        }
                    }
                    w if LIST_ENDS.contains(&w) => in_list[depth] = false,
                    _ => {}
                },
                _ => {}
            }
            i += 1;
        }
        out
    }
}

/// The relation at `i` and the index after it; None for a function call.
fn relation_at(tokens: &[Token], i: usize) -> (usize, Option<Relation>) {
    let (mut j, mut hole, mut name) = (i, false, None);
    loop {
        match tokens.get(j) {
            Some(Token::Hole) => hole = true,
            Some(Token::Word(w) | Token::Quoted(w)) => name = Some(w.as_str()),
            _ => break,
        }
        j += 1;
        if tokens.get(j) != Some(&Token::Punct('.')) {
            break;
        }
        j += 1;
    }
    if hole {
        return (j, Some(Relation::Hole));
    }
    if tokens.get(j) == Some(&Token::Punct('(')) {
        return (j, None);
    }
    let guarded = name.is_some_and(|name| GUARDED.contains(&name));
    (j, Some(if guarded { Relation::Guarded } else { Relation::Other }))
}

/// The index after a lock mode that starts at `i`, if one does. A piece counts as a mode only in a
/// statement (after a `SELECT`): prose says "for {what}" too.
fn lock_mode(tokens: &[Token], i: usize, statement: bool) -> Option<usize> {
    let word = |k: usize| match tokens.get(k) {
        Some(Token::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    match (word(i), word(i + 1), word(i + 2)) {
        (Some("update" | "share"), ..) => Some(i + 1),
        (Some("key"), Some("share"), _) => Some(i + 2),
        (Some("no"), Some("key"), Some("update")) => Some(i + 3),
        _ if statement && tokens.get(i) == Some(&Token::Hole) => Some(i + 1),
        _ => None,
    }
}

/// Whether the `OF` list that starts at `i` names a piece.
fn of_list_has_hole(tokens: &[Token], mut i: usize) -> bool {
    loop {
        match tokens.get(i) {
            Some(Token::Hole) => return true,
            Some(Token::Word(_) | Token::Quoted(_)) => {}
            _ => return false,
        }
        i += 1;
        match tokens.get(i) {
            Some(Token::Punct(',' | '.')) => i += 1,
            _ => return false,
        }
    }
}

fn line_of(source: &str, at: usize) -> usize {
    source[..at].bytes().filter(|&c| c == b'\n').count() + 1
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
        let dir = entry?.path().join("src");
        if dir.is_dir() {
            scan.walk(crates, &dir, &mut violations, &mut audited)?;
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
    assert_eq!(lines, [2, 3, 4, 5, 6], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| why.contains("fragment")), "{found:#?}");
    Ok(())
}

#[test]
fn locks_of_other_tables_and_lock_words_in_comments_pass() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        // "select id from document for update" in a comment is not a lock
        /* select id from review_item for share */
        let _ = "select id from quarantine_item where id = any($1) order by id for update";
        let _ = "select i.source_id from source_item i order by i.source_id for update of i";
        let _ = "select id from family_ancestor_document where id = any($1) for update";
        let _ = "select id from document where id = $1";
        let _ = "select household_id from profile where id = $1 for key share";
        // table names inside string constants name no relation
        let _ = "select id from job where kind <> 'source.poll' and note = E'document\\' for update' for update skip locked";
        let _ = format!("select {note_cols} from note where id = $1 for update");
        let _ = "lock table only wearable_sample in access share mode";
        let _ = format!("select p.id from profile p join profile_grant g on g.profile_id = p.id for {profile_lock} of p for share of g");
        // a column, a function or an alias with a guarded name is no relation
        let _ = "select j.source, j.document from job j where j.id = $1 for update";
        let _ = "select x from generate_series(1, 3) source, job j where j.id = x for update of j";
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
        let _ = "select pg_advisory_xact_lock(hashtext('ownhealth.mail_move'), hashtext($1))";
        let _ = "ownhealth.import.staging:";
    "#;
    let keys: Vec<_> = scan.advisory_keys(source).into_iter().map(|(_, key)| key).collect();
    assert_eq!(keys, ["ownhealth.blob:", "ownhealth.blob_copy", "ownhealth.mail_move"]);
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
        // a `--` inside a dollar-quoted string starts no comment either
        "select id from document where filename = $$--report.pdf$$ for update",
        "select id from document where filename = $name$a -- b$name$ for update",
        // a tag of non-ASCII letters is a tag too, so its `--` starts no comment
        "select id from document where filename = $é$--$é$ for update",
        // a `$` inside a name starts no dollar quote, so the `$x$` of the comment closes nothing
        "select id from document d$x$ where id = $1 for update -- $x$",
        // a dollar body is a constant: its apostrophe opens no string that hides the lock clause
        "select * from (select id from document where filename = $$'$$ for update) d where 'x' = 'x'",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    // A lock clause that only a comment holds is no lock.
    let commented = [
        "select id from document where id = $1 -- for update",
        "select id from document where id = $1 /* for update */",
        // a real comment after a dollar-quoted string still hides what follows it
        "select id from document where filename = $$--report.pdf$$ -- for update",
        // lock words inside a dollar body are text
        "select id from document where filename = $$ for update $$",
        "select id from document where filename = $é$ for update $é$",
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

/// A raw string ends at a quote with as many `#` as its opener, however many that is: a quote with
/// fewer inside it, here in an SQL comment, ends nothing.
#[test]
fn a_raw_string_ends_at_its_own_delimiter() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = "let _ = r####\"select id from document where id = $1 /* \"## */ for update\"####;\n";
    let found = scan.source_locks(source);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].1.ends_with("for update"), "{found:#?}");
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
    assert_eq!(found[0].2, "names a table of the review order");
    Ok(())
}

#[test]
fn a_schema_qualified_piece_after_a_comma_is_a_fragment() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let a = format!("select j.id from job j, public.{table} d for update");
        let b = format!("select j.id from job j, public . {table} d where d.id = j.id for update of j");
        let c = format!("select j.id from job j, ({table}) d for update of j");
        let ok = format!("select j.id, {cols} from job j, public.note n for update of j");
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3, 4], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| why.contains("fragment")), "{found:#?}");
    Ok(())
}
