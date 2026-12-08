//! Every lock of the review lock order is taken in `ownhealth-core/src/lock_set.rs`, through its
//! plans and sets, and nowhere else. This scan reads every string literal of every crate's `src` (code
//! and comments apart) and fails on:
//!
//! - a literal with a row lock clause (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`,
//!   or `FOR {mode}` after a `SELECT`) or `LOCK TABLE` that names a table of the order (`GUARDED`) anywhere in its SQL:
//!   in a join, a subquery, a CTE, a quoted identifier. The scan does not try to work out which relation
//!   the clause locks, so no derived table, alias or nesting can hide one. Only string constants are
//!   left out, cut by PostgreSQL's own rules (`''` inside a string, backslash escapes only in `E''`); a
//!   quote the scan cannot close leaves the rest of the literal in view;
//! - a literal with a lock clause that is no whole statement: without `FROM` or `LOCK TABLE`, or with a
//!   `{...}` piece that `format!` fills in where a table or a lock goes. SQL built from fragments cannot
//!   be checked, so it fails until reviewed;
//! - the key of a blob, export, blob copy or mail-move advisory lock in any literal.
//!
//! The scan reads each literal as the program sees it (Rust escapes decoded). Test modules in their own
//! files (`tests.rs`, `tests/`) are skipped: their gates lock rows on purpose.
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
// reason it keeps the lock order.
const AUDITED: &[(&str, &str)] = &[
    // Profile and upload advisory lock are already held for a reviewed duplicate.
    (
        "ownhealth-core/src/documents.rs",
        "select status = 'active' and profile_id is not distinct from $2 from document where id = $1 for update",
    ),
    // The metadata operation holds the profile and grant before reading the document.
    (
        "ownhealth-core/src/documents.rs",
        "select revision, doc_type, flags ? 'cgm_csv' as cgm, status from document where id = $1 and profile_id = $2 for update",
    ),
    // Detail reads take the profile, then only the proposal row.
    (
        "ownhealth-core/src/documents/import_transfer.rs",
        "select t.*, false as expired, 'open'::text as review_status from import_transfer t join review_item r on r.id = t.proposal_id where t.proposal_id = $1 and t.profile_id = $2 and r.status = 'open' for share of r",
    ),
    // Quote mutations lock the quote's profile before the document.
    (
        "ownhealth-core/src/notes.rs",
        "select d.id, d.pages from src s join document d on d.id = s.document_id where s.id = $1 and s.profile_id = $2 and d.profile_id = $2 and d.status = 'active' for share of d",
    ),
    // Export jobs lock the profile and export key before reading the document.
    (
        "ownhealth-devices/src/garmin_zip.rs",
        "select profile_id, encode(blob_sha256, 'hex'), flags, status from document where id = $1 and mime = $2 for update",
    ),
    (
        "ownhealth-ingest-structured/src/apple_health/mod.rs",
        "select flags from document where id = $1 and profile_id = $2 and status = 'active' for update",
    ),
    (
        "ownhealth-ingest-structured/src/apple_health/mod.rs",
        "select profile_id, household_id, status, encode(blob_sha256, 'hex'), flags from document where id = $1 for update",
    ),
    // lock_profile_then_document for C-CDA and FHIR takes the profile before the document.
    (
        "ownhealth-ingest-structured/src/jobs.rs",
        "select profile_id, household_id, status, encode(blob_sha256, 'hex'), mime, filename, flags from document where id = $1 for update",
    ),
    // The study importer takes its profile and import locks before opening or refreshing an item.
    (
        "ownhealth-imaging/src/import.rs",
        "select id from review_item where kind = $1 and status = 'open' and ref_table = 'imaging_import' and ref_id = $2 and payload->>'study_uid' = $3 order by created_at, id limit 1 for update",
    ),
    // Link rebuild locks the import and reads the review rows without locking them.
    (
        "ownhealth-imaging/src/rebuild.rs",
        "select not links_complete from imaging_import where id = $1 for no key update",
    ),
    (
        "ownhealth-imaging/src/rebuild.rs",
        "select id from imaging_import where id = $1 for key share",
    ),
    // PDF and OCR import hold the profile and document before merging pending pages.
    (
        "ownhealth-ingest-pdf/src/import.rs",
        "select id, payload from review_item where document_id = $1 and kind = 'pending_document' and status = 'open' for update",
    ), // An OAuth token check locks its consent row, then the token and its user (`access::mcp_principal`):
    // OAuth tables only, the lock clauses of one statement built in place.
    ("ownhealth-core/src/access.rs", "for share of c"),
    ("ownhealth-core/src/access.rs", "for share of t, u"),
    // A transfer locks its own row (`of t`); its proposal's review item is read, not locked.
    (
        "ownhealth-core/src/documents/import_transfer.rs",
        "select t.*, (t.expires_at <= clock_timestamp()) as expired, r.status as review_status from import_transfer t left join review_item r on r.id = t.proposal_id where t.id = $1 and t.token_id = $2 and t.profile_id = $3 for update of t",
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
    lock: Regex,
    filled_lock: Regex,
    guarded: Regex,
    from: Regex,
    hole: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            // Skip comments and character literals before looking at ordinary and raw strings.
            literals: Regex::new(
                r#####"(?s)//[^\n]*|/\*.*?\*/|b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|(?P<sql>r###".*?"###|r##".*?"##|r#".*?"#|r".*?"|"(?:\\.|[^"\\])*")"#####,
            )?,
            lock: Regex::new(r"\bfor\s+(?:update|no\s+key\s+update|share|key\s+share)\b|\block\s+table\b")?,
            // a lock mode `format!` fills in, in a statement (prose says "for {what}" too)
            filled_lock: Regex::new(r"(?s)\bselect\b.*\bfor\s+\{")?,
            guarded: Regex::new(&format!(r"\b(?:{})\b", GUARDED.join("|")))?,
            from: Regex::new(r"\bfrom\b|\block\s+table\b")?,
            // a piece filled in where a relation or a locked alias goes
            hole: Regex::new(r"\b(?:from|join|table|only|update|into|using|of)\s+\{")?,
        })
    }

    /// Why a literal's lock needs review, if it does.
    fn verdict(&self, sql: &str) -> Option<&'static str> {
        let code = without_constants(sql);
        if !self.lock.is_match(&code) && !self.filled_lock.is_match(&code) {
            return None;
        }
        let from = self.from.find(&code);
        // after FROM, a piece that follows a comma may be another relation of the list
        let listed_hole = from.is_some_and(|from| {
            let rest = &code[from.start()..];
            rest.contains(", {") || rest.contains(",{")
        });
        if self.guarded.is_match(&code) {
            Some("names a table of the review order")
        } else if from.is_none() || listed_hole || self.hole.is_match(&code) {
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

    /// The lines of string literals that name an advisory lock key of the review order.
    fn advisory_keys(&self, source: &str) -> Vec<(usize, &'static str)> {
        self.literals
            .captures_iter(source)
            .filter_map(|token| {
                let literal = token.name("sql")?;
                let key = ADVISORY_KEYS.iter().find(|key| literal.as_str().contains(**key))?;
                Some((line_of(source, literal.start()), *key))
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

/// A literal as the scan compares it: the text the program sees, without double quotes (so a quoted
/// identifier reads as its name), lower case, one space between words.
fn normalize(literal: &str) -> String {
    let raw = literal.starts_with('r');
    let body = literal.trim_start_matches(['r', '#']).trim_end_matches('#');
    let body = body.strip_prefix('"').and_then(|b| b.strip_suffix('"')).unwrap_or(body);
    let text = if raw { body.to_string() } else { unescape(body) };
    let sql = text.replace('"', "").to_ascii_lowercase();
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The string a Rust (non-raw) literal holds. A line continuation, a line break or a tab becomes a
/// space: it separates words, so it cannot join or split a lock clause out of sight.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'r' | 't' | '0' | '\n') => {
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                out.push(' ');
            }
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
/// rest in view, so a constant never hides SQL.
fn without_constants(sql: &str) -> String {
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
            break;
        };
        if escapes {
            out.pop();
        }
        out.push_str("''");
        i = end + 1;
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
        .find(|(file, _)| *file == "ownhealth-devices/src/garmin_zip.rs")
        .expect("the Garmin export lock is audited");
    let found = scan.source_locks(&literals(&[audited]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(audited_lock(file, &found[0].1, &BTreeSet::new()).is_some(), "{found:?}");
    // The same statement with a review item locked in a scalar subquery is another statement.
    let widened = audited.replacen(
        "select profile_id,",
        "select (select id from review_item where document_id = $1 for update) as item, profile_id,",
        1,
    );
    let found = scan.source_locks(&literals(&[&widened]));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(audited_lock(file, &found[0].1, &BTreeSet::new()), None, "{found:?}");
    Ok(())
}
