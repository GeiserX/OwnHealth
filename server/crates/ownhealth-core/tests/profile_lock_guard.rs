//! Every lock of a `profile` row is taken in the lock primitive (`ownhealth-core/src/lock_set.rs`) or
//! in `ownhealth-core/src/access.rs` through the helpers built on it, and nowhere else. The primitive
//! records each lock for the debug-build order check of the family history head (`oh_history_lock`
//! refuses the head after a profile lock), so a profile lock taken in a path's own SQL would hide a
//! lock-order inversion that deadlocks with a move in production (#305 review round 5). This scan
//! reads every string literal of every crate's `src` (code and comments apart), cuts the SQL into
//! tokens as PostgreSQL reads it, and fails on:
//!
//! - a `profile` relation that a lock clause locks: a relation after `FROM`, `JOIN` or a comma of a
//!   `FROM` list, at any depth (a join, a derived table, a subquery, a CTE), with a row lock clause after
//!   it (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, or `FOR {mode}` after a
//!   `SELECT`), or named by `LOCK TABLE` (or by `LOCK` alone at the start of a statement: `TABLE` is
//!   optional). The scan does not work out which relation a clause locks: every
//!   relation before it counts, so no alias, `OF` list or nesting hides one;
//! - a literal with a lock clause that is no whole statement: without `FROM` or `LOCK TABLE`, with a
//!   `{...}` piece that `format!` fills in as a relation (`public.{table}` too) or in an `OF` list, or with
//!   a quote it cannot close. SQL built from fragments cannot be checked, so it fails until reviewed.
//!
//! The tokens come from the literal as the program sees it (Rust escapes decoded), without SQL comments
//! (as PostgreSQL cuts them, nested), string constants (`''` inside a string, backslash escapes only in
//! `E''`) and the quotes of quoted identifiers. So `for /* x */ update`, a `--` comment inside a lock
//! clause and a table name inside a constant are all read right. Test modules in their own files
//! (`tests.rs`, `tests/`) are skipped: their gates lock rows on purpose.
//!
//! The scanner is the one PR #324 wrote for the review lock order (`ownhealth/tests/review_lock_guard.rs`
//! there), pointed at `profile`. Out of scope: SQL split across several literals and joined by the
//! program. Each literal is scanned alone; a literal that ends in a lock clause with no `FROM`, or that
//! holds a `{...}` piece where a relation or a lock goes, still fails as a fragment.
//!
//! A lock that must stay outside the helpers is listed in `AUDITED`, as the scan normalizes the whole
//! literal, with the reason it locks no profile row. A literal must match its entry exactly, so a lock
//! added to it needs its own review.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

// Statements that name `profile` beside a lock clause, or are fragments, and lock no profile row; each
// with the reason.
const AUDITED: &[(&str, &str)] = &[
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
    // The version an update of a withdrawn fact comes after: the same tables, checked the same way.
    (
        "ownhealth-core/src/lifecycle.rs",
        "select status, sensitivity from {t} where id = $1 and profile_id = $2 for update",
    ),
    // The record a change replaces: observation or a `records::KINDS` table.
    (
        "ownhealth-mcp/src/tools/records/changes.rs",
        "select id from {table} where id = $1 for update",
    ),
    // Rederivation locks the observations it rewrites (`of o`); the profile is joined for its fields.
    (
        "ownhealth-normalize/src/store.rs",
        "select o.*, d.language as doc_lang, d.provider_name, p.household_id as household_id, p.sex_at_birth, p.birth_date, s.kind as src_kind, s.import_ref as src_import_ref from observation o join profile p on p.id = o.profile_id left join src s on s.id = o.src_id left join document d on d.id = o.document_id where o.status = 'current' and o.superseded_at is null and o.category = 'laboratory' and ($1::uuid is null or o.profile_id = $1) and ($2::timestamptz is null or o.effective_at >= $2) order by o.id for update of o",
    ),
    // Partition maintenance locks the wearable sample tables (`partition::TABLE`, `AHEAD` and their
    // partitions) and no row of the profile table.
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

/// The table whose rows a path locks only through the lock primitive and the helpers of `access.rs`.
const GUARDED: &[&str] = &["profile"];

/// The only files that lock a profile row: the lock primitive, and the helpers built on it.
const PRIMITIVES: &[&str] = &["ownhealth-core/src/lock_set.rs", "ownhealth-core/src/access.rs"];

struct Scan {
    literals: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            // Skip comments and character literals before looking at ordinary and raw strings.
            literals: Regex::new(
                r#####"(?s)//[^\n]*|/\*.*?\*/|b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|(?P<sql>r###".*?"###|r##".*?"##|r#".*?"#|r".*?"|"(?:\\.|[^"\\])*")"#####,
            )?,
        })
    }

    /// Why a literal's lock needs review, if it does.
    fn verdict(&self, sql: &str) -> Option<&'static str> {
        let (code, closed) = without_constants(sql);
        let statement = Statement::parse(&tokens(&code));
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
            Some("locks a profile row outside the lock primitive")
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
        self.literals
            .captures_iter(source)
            .filter_map(|token| {
                let literal = token.name("sql")?;
                let sql = normalize(literal.as_str());
                let why = self.verdict(&sql)?;
                Some((line_of(source, literal.start()), sql, why))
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
                if PRIMITIVES.contains(&name.as_ref()) || name.ends_with("/tests.rs") || name.contains("/tests/") {
                    continue;
                }
                let source = fs::read_to_string(&path)?;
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

/// A literal as the scan compares it: the text the program sees, without SQL comments (each becomes a
/// space, as PostgreSQL reads it), without double quotes (so a quoted identifier reads as its name),
/// lower case, one space between words.
fn normalize(literal: &str) -> String {
    let raw = literal.starts_with('r');
    let body = literal.trim_start_matches(['r', '#']).trim_end_matches('#');
    let body = body.strip_prefix('"').and_then(|b| b.strip_suffix('"')).unwrap_or(body);
    let text = if raw { body.to_string() } else { unescape(body) };
    let sql = without_comments(&text).replace('"', "").to_ascii_lowercase();
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The string a Rust (non-raw) literal holds. A line break stays one, since it ends a `--` comment;
/// a tab or a NUL becomes a space, as each separates words. A line continuation is removed with the
/// next line's indent and leaves nothing, as Rust removes it: one that splits a word joins the word
/// back (#328 review round 15).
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

/// `sql` (normalized) with each string constant cut down to `''`, as PostgreSQL lexes them with
/// `standard_conforming_strings` on: `''` stays inside a string, and a backslash escapes only in an
/// `E'...'` string (an `e` that does not end a longer word). A quote the scan cannot close leaves the
/// rest in view, so a constant never hides SQL, and answers false: the literal is no whole statement.
fn without_constants(sql: &str) -> (String, bool) {
    let chars: Vec<char> = sql.chars().collect();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\'' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let escapes = i >= 1 && chars[i - 1] == 'e' && (i < 2 || !word(chars[i - 2]));
        let mut j = i + 1;
        let end = loop {
            match chars.get(j) {
                None => break None,
                Some('\\') if escapes => j += 2,
                Some('\'') if chars.get(j + 1) == Some(&'\'') => j += 2,
                Some('\'') => break Some(j),
                Some(_) => j += 1,
            }
        };
        let Some(end) = end else {
            out.extend(&chars[i..]);
            return (out, false);
        };
        if escapes {
            out.pop();
        }
        out.push_str("''");
        i = end + 1;
    }
    (out, true)
}

/// A token of SQL with its comments and string constants gone: a word (a keyword, a name, `$1`), a
/// `{...}` piece that `format!` fills in, or one character of punctuation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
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
        if c == '{' {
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

/// What a relation of a statement is: `profile`, a piece filled in later, or another.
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
                    Token::Word(_) | Token::Hole => {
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
                    // `LOCK [ TABLE ] [ ONLY ] name`: `TABLE` is optional, so a `LOCK` that starts a
                    // statement locks what follows it whether or not `TABLE` comes next (#305 review
                    // round 6); elsewhere only `LOCK TABLE` counts, as prose says "lock" too
                    "lock" if word(i + 1) == Some("table") || starts_statement(tokens, i) => {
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

/// Whether the token at `i` starts a statement: the first of the literal, or after a `;`.
fn starts_statement(tokens: &[Token], i: usize) -> bool {
    i == 0 || tokens.get(i - 1) == Some(&Token::Punct(';'))
}

/// The relation at `i` and the index after it; None for a function call.
fn relation_at(tokens: &[Token], i: usize) -> (usize, Option<Relation>) {
    let (mut j, mut hole, mut name) = (i, false, None);
    loop {
        match tokens.get(j) {
            Some(Token::Hole) => hole = true,
            Some(Token::Word(w)) => name = Some(w.as_str()),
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
            Some(Token::Word(_)) => {}
            _ => return false,
        }
        i += 1;
        match tokens.get(i) {
            Some(Token::Punct(',' | '.')) => i += 1,
            _ => return false,
        }
    }
}

/// `text` (a decoded literal) with each SQL comment cut to a space, as PostgreSQL lexes them: `--` up to
/// the end of its line, `/* ... */` nested. A comment marker inside a string constant (`'...'`, with
/// `''` and `E''` escapes) or a quoted identifier (`"..."`) starts nothing. A quote or a block comment
/// the scan cannot close leaves the rest of the text in view, so a comment never hides SQL.
fn without_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            let escapes = c == '\'' && i >= 1 && matches!(chars[i - 1], 'e' | 'E') && (i < 2 || !word(chars[i - 2]));
            let mut j = i + 1;
            let end = loop {
                match chars.get(j) {
                    None => break None,
                    Some('\\') if escapes => j += 2,
                    Some(&q) if q == c && chars.get(j + 1) == Some(&c) => j += 2,
                    Some(&q) if q == c => break Some(j),
                    Some(_) => j += 1,
                }
            };
            let Some(end) = end else {
                out.extend(&chars[i..]);
                break;
            };
            out.extend(&chars[i..=end]);
            i = end + 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            out.push(' ');
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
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
                out.extend(&chars[i..]);
                break;
            }
            out.push(' ');
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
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
fn every_profile_lock_goes_through_the_access_helpers() -> anyhow::Result<()> {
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
        "Lock profile rows through access::lock_profile (or a helper built on it), or audit the statement:\n{}",
        violations.join("\n")
    );
    let stale: Vec<_> = AUDITED
        .iter()
        .enumerate()
        .filter(|(i, _)| !audited.contains(i))
        .collect();
    assert!(stale.is_empty(), "Remove stale profile lock exceptions: {stale:?}");
    Ok(())
}

/// Every probe as a Rust literal of a source file.
fn literals(probes: &[&str]) -> String {
    probes.iter().map(|probe| format!("let _ = {probe:?};\n")).collect()
}

/// Positive control: every shape of a profile lock the code base used, and the shapes a scan by line
/// would miss, fails.
#[test]
fn a_lock_clause_beside_profile_anywhere_in_the_literal_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "select 1 from profile where id = $1 for no key update",
        "select id from profile where id = $1 for share",
        "select household_id from profile where id = $1 for key share",
        "select birth_date, deceased from profile where id = $1 for update",
        r#"SELECT p.id FROM "profile" p
            FOR
            NO KEY UPDATE OF p"#,
        // the ICE reissue's old statement: the profile with its grant and account
        "select 1 from profile p join profile_grant g on g.profile_id = p.id join app_user u on u.id = g.user_id \
         where p.id = $1 and g.user_id = $2 and u.disabled_at is null for no key update of p for share of g, u",
        // locks the grant only, but names profile: reviewed, never guessed
        "select g.user_id from profile p join profile_grant g on g.profile_id = p.id for share of g",
        "select id from only public.profile where id = $1 for update",
        "select id from (select id from profile) for update",
        "with p as (select id from profile) select id from job for update",
        "select j.id from job j, public.profile p where p.id = j.id for update of j",
        "select j.id from job j join (note n join profile p on p.id = n.id) on j.id = n.id for update of j",
        "lock table job, profile in share mode",
        // `TABLE` is optional in PostgreSQL's `LOCK`
        "lock profile in share mode",
        "LOCK ONLY public.profile IN ROW EXCLUSIVE MODE NOWAIT",
        "select 1; lock job, profile",
        "select id from profile where id = $1 for /* lock */ update",
        "select id from profile where id = $1 for -- the lock\n no key update",
        "select id from note where body = 'it''s' or id in (select id from profile) for share",
    ];
    let found = scan.source_locks(&literals(&probes));
    assert_eq!(found.len(), probes.len(), "missed: {found:#?}");
    Ok(())
}

/// #328 review round 15: a line continuation leaves nothing, as Rust removes it with the next line's
/// indent. One that splits the table name or the lock words is still the lock; one between words
/// still separates them, through its indent.
#[test]
fn a_line_continuation_inside_a_word_still_reads_as_the_lock() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = "let _ = \"select id from pro\\\n            file where id = $1 for update\";\n\
                  let _ = \"select id from profile where id = $1 for no key up\\\n   date\";\n\
                  let _ = \"select id from profile where id = $1 for \\\n   share\";\n\
                  let _ = \"select id from pro\\\n   file_key where id = $1 for update\";\n";
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [1, 3, 5], "{found:#?}");
    // the control: the same literal with the table name on one line
    assert_eq!(
        scan.source_locks(&literals(&["select id from profile where id = $1 for update"]))
            .len(),
        1
    );
    Ok(())
}

#[test]
fn a_lock_clause_in_sql_built_from_pieces_fails() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let lock_rows = if lock { " for update" } else { "" };
        let row = format!("select * from {t} where id = $1 for update");
        let alias = format!("select n.id from note n join {t} x on x.id = n.id for update of {alias}");
        let ok = "select id from job where state = 'queued' order by id limit 1 for update skip locked";
    "#;
    let found = scan.source_locks(source);
    let lines: Vec<_> = found.iter().map(|(line, ..)| *line).collect();
    assert_eq!(lines, [2, 3, 4], "{found:#?}");
    assert!(found.iter().all(|(_, _, why)| why.contains("fragment")), "{found:#?}");
    Ok(())
}

#[test]
fn locks_of_other_tables_and_lock_words_in_comments_and_constants_pass() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        // "select id from profile for update" in a comment is not a lock
        /* select id from profile for share */
        let _ = "select id from document where id = $1 for update";
        let _ = "select id from profile where id = $1";
        let _ = "select wrapped_dek is not null from profile_key where profile_id = $1 for update";
        let _ = "select 1 from profile_grant where profile_id = $1 and user_id = $2 for share";
        // a table name inside a string constant names no relation
        let _ = "select id from job where note = 'from profile for update' for update skip locked";
        // a column with the guarded name is no relation
        let _ = "select j.profile from job j where j.id = $1 for update";
        // a relation after the lock clause is not locked by it
        let _ = "select id from job for update skip locked";
        // "lock" in prose, not at the start of a statement, is no lock
        let _ = "could not lock profile rows in time";
        let _ = "lock job in share mode";
    "#;
    let found = scan.source_locks(source);
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}

#[test]
fn an_audited_lock_with_another_lock_in_its_statement_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let (file, audited) = AUDITED
        .iter()
        .find(|(_, sql)| sql.starts_with("select ") && sql.contains(" from "))
        .expect("an audited whole statement");
    let found = scan.source_locks(&literals(&[audited]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(audited_lock(file, &found[0].1, &BTreeSet::new()).is_some(), "{found:?}");
    let widened = format!("{audited} -- ");
    let widened = widened.replacen(
        "select ",
        "select (select id from profile where id = $9 for update) as p, ",
        1,
    );
    let found = scan.source_locks(&literals(&[&widened]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(audited_lock(file, &found[0].1, &BTreeSet::new()), None, "{found:?}");
    Ok(())
}
