//! Every lock of the review lock order is taken in `ownhealth-core/src/lock_set.rs`, through its
//! plans and sets, and nowhere else. This scan reads every string literal of every crate's `src` and
//! `examples` (code and comments apart) and hands the SQL to PostgreSQL's own parser (`pg_query`, libpg_query,
//! a dev-dependency of this test only). It fails on:
//!
//! - a statement with a row lock clause (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`,
//!   `FOR KEY SHARE`) or a `LOCK [TABLE]` that names a relation of the order's tables (`GUARDED`)
//!   anywhere in its parse tree: a join, a derived table, a subquery, a CTE, `USING`, `UPDATE ... FROM`,
//!   `TABLE x`. The scan does not work out which relation a clause locks: every relation of the
//!   statement counts, so no alias, `OF` list or nesting hides one;
//! - a literal with a lock clause that PostgreSQL cannot parse (a fragment of a statement, a quote it
//!   cannot close);
//! - a `format!` literal that locks: one with a `{...}` piece and a lock clause, wherever the piece
//!   goes. A piece parses as a name (a table, an alias, a column, a condition), so the parser cannot
//!   tell what the program puts there: SQL built from pieces fails until its exact text is reviewed in
//!   `AUDITED`. A piece where the lock strength goes (`FOR {mode}`, `FOR NO KEY {mode}`,
//!   `FOR KEY {mode}`) counts as a lock clause;
//! - SQL that the parser reads as a string (a `DO` block, a `CREATE FUNCTION` or `CREATE PROCEDURE`
//!   body, an `EXECUTE`): each string constant of it is scanned as SQL of its own, and one that locks,
//!   that cannot be read, or that a `format!` piece supplies fails; and a `QueryBuilder`, which builds
//!   its statement at run time, until its file is reviewed (`BUILDERS`);
//! - the key of a blob, plain-copy, export, blob copy or mail-move advisory lock in any literal, and
//!   a call of the copy lock's private functions outside the primitive.
//!
//! The parser reads the literal as the program sees it (Rust escapes decoded, raw strings of any
//! number of `#`), so comments (nested too), string constants (`E''` and dollar quotes too) and
//! quoted identifiers are read exactly as PostgreSQL 17 reads them. Test modules in their own files
//! (`tests.rs`, `tests/`) are skipped: their gates lock rows on purpose.
//!
//! The literals of one `concat!` are scanned joined, as the compiler joins them; an argument that is
//! no literal of the call (a constant, another macro) joins as a piece the scan cannot read, so a lock
//! clause around it fails, and the advisory keys are read in the joined literals too. Every statement
//! of a literal is read, so a body after another statement is scanned as well. SQL that the program
//! joins at run time (`format!` arguments that are themselves SQL, `String::push_str`) is scanned piece
//! by piece: a lock clause alone does not parse and fails as a fragment, and a statement with a hole
//! for the clause has a piece and fails until reviewed. The runtime order check (`LockSet::acquire` in a
//! debug build) covers what goes through the primitive.
//!
//! A lock that must stay outside the primitive is listed in `AUDITED`, as the scan normalizes the whole
//! literal (comments cut, double quotes dropped, lower case, one space between words), with the reason
//! it keeps the order. A literal must match its entry exactly, so a lock added to it needs its own
//! review. The order of calls into `lock_set.rs` is checked as the code runs: a debug build refuses a
//! lock that ranks below one its transaction holds (`LockSet::acquire`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use pg_query::protobuf::Token;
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
    // A column list from a constant (`EDGE_COLUMNS`, `NOTE_COLS`, `DIRECTIVE_COLS`, `CYCLE_COLS`): the
    // row of its own table, none of the review order.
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
    "quarantine_item",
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
    "ownhealth.blob_plain",
    "ownhealth:exports:",
    "ownhealth.blob_copy",
    "ownhealth.mail_move",
];

/// The folders of each crate this scan reads, the same as `tests/blob_claims.rs` reads: the library and
/// binaries, and the examples, which run against a real database too.
const SOURCE_DIRS: &[&str] = &["src", "examples"];

/// The only file that takes these locks.
const PRIMITIVE: &str = "ownhealth-core/src/lock_set.rs";

/// The copy lock's raw functions: private to the primitive, so every caller goes through the ranked
/// copy lock and its order check.
const PRIVATE_CALLS: &[&str] = &["removal_side", "removal_lock"];

/// The files that build SQL with `QueryBuilder`, with the reason none of it locks. None does today.
const BUILDERS: &[(&str, &str)] = &[];

const LOCKED_GUARDED: &str = "names a table of the review order in a statement that locks";
const UNPARSED: &str = "is a fragment of SQL with a lock clause that PostgreSQL cannot parse";
const PIECE: &str = "is a fragment: a statement `format!` fills in, with a lock clause, cannot be checked";
const BODY: &str =
    "runs SQL the parser reads as a string (a DO block, a function body, EXECUTE) that locks or is out of view";

/// A string literal of a Rust source file: where it starts and the text the program sees.
struct Literal {
    start: usize,
    /// Just past its closing quote.
    end: usize,
    text: String,
}

/// A `concat!` call: where it starts, just past its end, its text with each argument that is no
/// literal as a piece ([`GAP`]), and its literals alone, joined.
struct Concat {
    start: usize,
    end: usize,
    text: String,
    literals: String,
}

/// What a `concat!` argument that is no literal joins as: a `format!` piece the scan cannot read.
const GAP: &str = "{ohgap}";

struct Scan {
    /// A `format!` piece: `{name}`, `{0}`, `{}`, with a format spec; `{{` and `}}` are literal braces.
    piece: Regex,
    /// A lock clause in text the scanner cannot cut into tokens (a quote or a comment it cannot close).
    loose: Regex,
    private_calls: Regex,
    /// The start of a `concat!` call.
    concat: Regex,
    builder: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            piece: Regex::new(r"\{\{|\}\}|\{(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]*)(?::[^{}]*)?\}")?,
            loose: Regex::new(
                r#"\bfor\s+(?:no\s+key\s+update|key\s+share|update|share)\b|(?:^|;)\s*lock\s+(?:table\b|only\b|[a-z_"][a-z0-9_."$]*(?:\s*,\s*[a-z_"][a-z0-9_."$]*)*\s+in\b)"#,
            )?,
            private_calls: Regex::new(&format!(r"\b(?:{})\s*\(", PRIVATE_CALLS.join("|")))?,
            concat: Regex::new(r"\bconcat!\s*[(\[{]")?,
            builder: Regex::new(r"\bQueryBuilder\b")?,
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
                    let lower = out.to_ascii_lowercase();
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

    /// Why a literal's lock needs review, if it does. A literal that PostgreSQL cannot parse fails when
    /// it holds a lock clause of its own words (`FOR UPDATE`, `LOCK TABLE x`, `LOCK x IN ...`). A
    /// literal with a `format!` piece and a lock clause fails when it reads as SQL: it parses, it holds a
    /// lock clause of its own words, or it starts as a statement does. A piece that may be a lock
    /// strength counts as one, so `for {mode}` fails, while a message such as `"no text for {key}"`,
    /// which is none of those, is no fragment.
    fn verdict(&self, text: &str) -> Option<&'static str> {
        let pieces = self
            .piece
            .find_iter(text)
            .any(|piece| !matches!(piece.as_str(), "{{" | "}}"));
        let sql = self.with_pieces(text, true);
        let Some(tokens) = tokens(&sql) else {
            // PostgreSQL could not run it alone; a lock clause in it is a fragment.
            return self.loose.is_match(&sql.to_ascii_lowercase()).then_some(UNPARSED);
        };
        let lexed: Vec<String> = tokens.iter().map(|(_, word)| word.clone()).collect();
        if runs_a_body(&lexed) {
            // The parser reads a body as a string constant: scan each one as SQL of its own. A body that
            // a piece supplies, or that cannot be read, is out of view and fails.
            let bodies: Vec<&str> = tokens
                .iter()
                .filter(|(kind, _)| *kind == Token::Sconst as i32)
                .map(|(_, word)| word.as_str())
                .collect();
            if bodies.is_empty() && pieces && starts_a_statement(&lexed) {
                return Some(BODY);
            }
            for body in bodies {
                if unquote(body).is_none_or(|body| self.verdict(&body).is_some()) {
                    return Some(BODY);
                }
            }
        }
        if !has_lock(&lexed) {
            return None;
        }
        let parsed = pg_query::parse(&sql);
        if pieces {
            let own = words(&self.with_pieces(text, false)).is_some_and(|own| has_lock(&own));
            return (parsed.is_ok() || own || starts_a_statement(&lexed)).then_some(PIECE);
        }
        let Ok(parsed) = parsed else {
            return Some(UNPARSED);
        };
        let tree = serde_json::to_value(&parsed.protobuf).expect("a parse tree serializes");
        for statement in tree["stmts"].as_array().into_iter().flatten() {
            let mut found = Found::default();
            found.walk(statement);
            if found.lock && found.guarded {
                return Some(LOCKED_GUARDED);
            }
        }
        None
    }

    /// The literals of `source` whose lock needs review, normalized, with their line.
    fn source_locks(&self, source: &str) -> Vec<(usize, String, &'static str)> {
        let literals = rust_literals(source);
        let concats = self.concats(source, &literals);
        // a literal of a `concat!` is scanned joined with the others, as the compiler joins them
        let joined = |literal: &&Literal| concats.iter().any(|c| c.start < literal.start && literal.start < c.end);
        let mut found: Vec<(usize, String, &'static str)> = literals
            .iter()
            .filter(|literal| !joined(literal))
            .filter_map(|literal| {
                let why = self.verdict(&literal.text)?;
                Some((line_of(source, literal.start), normalize(&literal.text), why))
            })
            .collect();
        for joined in &concats {
            if let Some(why) = self.verdict(&joined.text) {
                found.push((line_of(source, joined.start), normalize(&joined.text), why));
            }
        }
        found.sort_by_key(|(line, ..)| *line);
        found
    }

    /// The text of each `concat!` call: its literals joined, as the compiler joins them. An argument that
    /// is no literal of the call itself (a constant, another macro such as `env!` or `stringify!`, a
    /// literal nested in one) is text the scan cannot read: it joins as a `format!` piece (`{ohgap}`), so
    /// a statement with a lock clause around it fails as a piece does, and the literals around it are
    /// still read joined (`literals`, for the advisory keys).
    fn concats(&self, source: &str, literals: &[Literal]) -> Vec<Concat> {
        let mut out = Vec::new();
        for call in self.concat.find_iter(source) {
            let mut depth = 0usize;
            let mut at = call.end() - 1;
            let (mut text, mut joined) = (String::new(), String::new());
            let mut gap = false;
            let mut inside = literals.iter().filter(|literal| literal.start >= call.end()).peekable();
            while at < source.len() {
                if let Some(literal) = inside.next_if(|literal| literal.start == at) {
                    if depth == 1 {
                        text.push_str(&literal.text);
                        joined.push_str(&literal.text);
                    } else if !gap {
                        text.push_str(GAP);
                        gap = true;
                    }
                    at = literal.end;
                    continue;
                }
                let byte = source.as_bytes()[at];
                match byte {
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    b',' if depth == 1 => gap = false,
                    _ if byte.is_ascii_whitespace() => {}
                    _ if !gap => {
                        text.push_str(GAP);
                        gap = true;
                    }
                    _ => {}
                }
                at += 1;
            }
            out.push(Concat {
                start: call.start(),
                end: at,
                text,
                literals: joined,
            });
        }
        out
    }

    /// The lines that build SQL with `QueryBuilder`.
    fn builders(&self, source: &str) -> Vec<usize> {
        self.builder
            .find_iter(source)
            .map(|found| line_of(source, found.start()))
            .collect()
    }

    /// The lines of string literals that name an advisory lock key of the review order, alone or joined
    /// by a `concat!` (its literals read together, whatever arguments stand between them).
    fn advisory_keys(&self, source: &str) -> Vec<(usize, &'static str)> {
        let literals = rust_literals(source);
        let concats = self.concats(source, &literals);
        // a literal of a `concat!` is read joined with the others, as the compiler joins them
        let joined = |literal: &&Literal| concats.iter().any(|c| c.start < literal.start && literal.start < c.end);
        let texts = literals
            .iter()
            .filter(|literal| !joined(literal))
            .map(|literal| (literal.start, literal.text.as_str()))
            .chain(concats.iter().map(|c| (c.start, c.literals.as_str())));
        let mut found: Vec<(usize, &'static str)> = texts
            .filter_map(|(start, text)| {
                let text = text.to_ascii_lowercase();
                let key = ADVISORY_KEYS.iter().find(|key| text.contains(**key))?;
                Some((line_of(source, start), *key))
            })
            .collect();
        found.sort_by_key(|(line, _)| *line);
        found
    }

    /// The lines that call a private function of the copy lock.
    fn private_calls(&self, source: &str) -> Vec<usize> {
        self.private_calls
            .find_iter(source)
            .map(|call| line_of(source, call.start()))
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
                for line in self.private_calls(&source) {
                    violations.push(format!("{name}:{line}: a private function of the copy lock"));
                }
                if !BUILDERS.iter().any(|(file, _)| *file == name) {
                    for line in self.builders(&source) {
                        violations.push(format!("{name}:{line}: SQL built with QueryBuilder"));
                    }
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

/// The text of a string constant as PostgreSQL's scanner cut it (`'...'`, `E'...'`, `$tag$...$tag$`).
/// None for a shape it does not read, which the caller treats as unreadable.
fn unquote(constant: &str) -> Option<String> {
    if let Some(rest) = constant.strip_prefix('$') {
        let tag_end = rest.find('$')?;
        let tag = &constant[..tag_end + 2];
        return constant.strip_prefix(tag)?.strip_suffix(tag).map(str::to_string);
    }
    let (escapes, quoted) = match constant.strip_prefix(['e', 'E']) {
        Some(rest) => (true, rest),
        None => (false, constant),
    };
    let inner = quoted.strip_prefix('\'')?.strip_suffix('\'')?;
    let inner = if escapes {
        inner.replace("\\'", "'")
    } else {
        inner.to_string()
    };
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
                        && matches!(word(i + 2), None | Some("in" | "nowait" | "," | ";" | ".")))))
    })
}

/// What a statement's parse tree holds.
#[derive(Default)]
struct Found {
    lock: bool,
    guarded: bool,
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

/// Every string literal of a Rust source file, comments and char literals skipped, raw strings with
/// any number of `#`, byte and C strings too.
fn rust_literals(source: &str) -> Vec<Literal> {
    let bytes = source.as_bytes();
    let ident = |at: usize| at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
    let mut literals = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 0;
                while i < bytes.len() {
                    if bytes[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 2;
                    } else if bytes[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                // A char literal, or a lifetime or label.
                let rest = &source[i + 1..];
                if rest.starts_with('\\') {
                    let end = rest
                        .get(2..)
                        .and_then(|r| r.find('\''))
                        .map_or(source.len(), |at| i + 1 + 2 + at);
                    i = end + 1;
                } else if let Some(c) = rest.chars().next()
                    && rest[c.len_utf8()..].starts_with('\'')
                {
                    i += 1 + c.len_utf8() + 1;
                } else {
                    i += 1;
                }
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                let body = source.get(start + 1..i.min(bytes.len())).unwrap_or("");
                literals.push(Literal {
                    start,
                    end: (i + 1).min(bytes.len()),
                    text: unescape(body),
                });
                i += 1;
            }
            b'r' if !ident(i) || (matches!(bytes[i - 1], b'b' | b'c') && !ident(i - 1)) => {
                let hashes = bytes[i + 1..].iter().take_while(|&&c| c == b'#').count();
                let open = i + 1 + hashes;
                if bytes.get(open) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let close: String = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
                let end = source[open + 1..].find(&close).map_or(source.len(), |at| open + 1 + at);
                literals.push(Literal {
                    start: i,
                    end: (end + close.len()).min(bytes.len()),
                    text: source[open + 1..end].to_string(),
                });
                i = (end + close.len()).min(bytes.len());
            }
            _ => i += 1,
        }
    }
    literals
}

/// The string a Rust (non-raw) literal holds. Only a line continuation (`\` before a line break)
/// skips the whitespace after it.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some('\n') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some('x') => {
                let hex: String = chars.by_ref().take(2).collect();
                out.push(u8::from_str_radix(&hex, 16).map_or('\u{fffd}', char::from));
            }
            Some('u') => {
                let code: String = chars.by_ref().take_while(|c| *c != '}').filter(|c| *c != '{').collect();
                out.push(
                    u32::from_str_radix(&code, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or('\u{fffd}'),
                );
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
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
    let scan = Scan::new()?;
    let source = "
        let mut q = sqlx::QueryBuilder::new(\"select id from document where id in (\");
        let named = \"QueryBuilder in a literal counts too\";
    ";
    assert_eq!(scan.builders(source), [2, 3]);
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
        // table names inside string constants name no relation
        let _ = "select id from job where kind <> 'source.poll' and note = E'document\\' for update' for update skip locked";
        let _ = "lock table only wearable_sample in access share mode";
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
        let _ = format!("ownhealth.blob_plain:{sha}");
        let _ = "select pg_advisory_xact_lock(hashtext('ownhealth.mail_move'), hashtext($1))";
        let _ = "ownhealth.import.staging:";
    "#;
    let keys: Vec<_> = scan.advisory_keys(source).into_iter().map(|(_, key)| key).collect();
    assert_eq!(
        keys,
        [
            "ownhealth.blob:",
            "ownhealth.blob_copy",
            "ownhealth.blob_plain",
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
        "select id from job where note = $$ from document $$ for update skip locked",
        "select id from job where note = $tag$ ' from document $tag$ for update skip locked",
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
fn a_call_of_the_copy_lock_s_private_functions_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = "
        let free = removal_side(&mut tx, true).await?;
        let free = blobs::removal_lock (&mut tx, false).await?;
        let free = blobs::claim_folders(&mut tx).await?;
    ";
    assert_eq!(scan.private_calls(source), [2, 3]);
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
    let texts: Vec<_> = rust_literals(source).into_iter().map(|literal| literal.text).collect();
    assert_eq!(texts, ["one", "two \"#\" quotes", "three", "tab\therejoined", "four"]);
}
