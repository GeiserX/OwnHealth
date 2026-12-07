//! Every lock of the review lock order is taken in `ownhealth-core/src/lock_set.rs`, through its
//! plans and sets, and nowhere else. This scan fails on a lock taken anywhere else:
//!
//! - an explicit `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE` or `FOR KEY SHARE` read of
//!   `document`, `review_item`, `candidate_row` or `imaging_import` in a complete Rust SQL literal
//!   (use `FOR ... OF <alias>` when a query also reads other relations; an unresolved target in a
//!   literal that reads a guarded table counts);
//! - the key of a blob, export or blob copy advisory lock in any string literal.
//!
//! The scan excludes locks taken by `UPDATE` and `DELETE`, foreign-key key-share locks, locks on
//! `profile` (step 1, which a path takes first), `source`, `genome_dataset` and `imaging_study`,
//! SQL assembled from fragments, and the order of helper calls outside the plans. The locks listed in
//! `AUDITED` predate the primitive: each is one row a path locks after its profile and before nothing
//! else of the order, and its reason says why.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

// Existing locks with an audited caller, as the scan normalizes the whole statement. A
// statement must match one entry exactly, so a lock added anywhere in it (a scalar subquery
// too) or a second lock in one of these files still needs its own review.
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
        "ownhealth-devices/src/cgm_csv.rs",
        "select profile_id, encode(blob_sha256, 'hex'), flags, status, doc_type from document where id = $1 for no key update",
    ),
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
    ),
];

/// The tables of the review lock order whose rows a path meets through documents and review items.
/// Locks of one `source`, `genome_dataset` or `imaging_study` row stay outside the scan: connector
/// and study paths take them alone.
const GUARDED: &[&str] = &["document", "review_item", "candidate_row", "imaging_import"];

/// The key prefixes of the advisory locks of the review lock order (`lock_set.rs`).
const ADVISORY_KEYS: &[&str] = &["ownhealth.blob:", "ownhealth:exports:", "ownhealth.blob_copy"];

/// The only file that takes these locks.
const PRIMITIVE: &str = "ownhealth-core/src/lock_set.rs";

struct Scan {
    literals: Regex,
    relations: Regex,
    alias: Regex,
    locks: Regex,
}

impl Scan {
    fn new() -> Result<Self, regex::Error> {
        Ok(Self {
            // Skip comments and character literals before looking at ordinary and raw strings.
            literals: Regex::new(
                r#####"(?s)//[^\n]*|/\*.*?\*/|b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|(?P<sql>r###".*?"###|r##".*?"##|r#".*?"#|r".*?"|"(?:\\.|[^"\\])*")"#####,
            )?,
            relations: Regex::new(
                r"(?:(?:\bfrom|\bjoin)\s+|,\s*)(?:only\s+)?(?:(?:\w+\.)?(\w+)\b|\(\s*(?:\w+\.)?(\w+)\s*\))",
            )?,
            alias: Regex::new(r"^\s+(?:as\s+)?(\w+)")?,
            locks: Regex::new(r"\bfor\s+(?:update|no key update|share|key share)\b(?: of (\w+(?:\s*,\s*\w+)*))?")?,
        })
    }

    fn locks_dependencies(&self, sql: &str) -> bool {
        // Quoted values name no relation and open no scope.
        let sql = &blank_quoted(sql);
        let groups = groups(sql);
        // The innermost parenthesized group around `at`; None is the statement itself.
        let scope = |at: usize| groups.iter().rposition(|&(open, close)| open < at && at < close);
        let mut reads_guarded = false;
        // Per scope: guarded targets, other targets, and derived tables (alias, reads a guarded table).
        let mut guarded = BTreeSet::new();
        let mut other = BTreeSet::new();
        for relation in self.relations.captures_iter(sql) {
            let name = relation
                .get(1)
                .or_else(|| relation.get(2))
                .expect("relation name")
                .as_str();
            let found = relation.get(0).expect("relation match");
            let target = self.alias_after(sql, found.end()).unwrap_or(name);
            if GUARDED.contains(&name) {
                reads_guarded = true;
                guarded.insert((scope(found.start()), target));
            } else {
                other.insert((scope(found.start()), target));
            }
        }
        // A CTE body: its rows are not locked by a lock of the SELECT that follows its WITH.
        let cte_body = |&(open, _): &(usize, usize)| {
            let before = sql[..open].trim_end();
            before.ends_with(" as") || before.ends_with("materialized")
        };
        let mut derived = BTreeSet::new();
        for (index, &(open, close)) in groups.iter().enumerate() {
            let before = sql[..open].trim_end();
            let body = sql[open + 1..close].trim_start();
            let derived_table = ["from", "join", ","].iter().any(|word| before.ends_with(word))
                && (body.starts_with("select") || body.starts_with("with"));
            if !derived_table {
                continue;
            }
            let Some(alias) = self.alias_after(sql, close + 1) else {
                continue;
            };
            let within = |at: usize| at == index || (open < groups[at].0 && groups[at].1 < close);
            // A guarded read inside a CTE body of this derived table is not one of its locked rows.
            let in_cte = |at: usize| {
                groups.iter().enumerate().any(|(b, span)| {
                    b != index
                        && within(b)
                        && cte_body(span)
                        && (b == at || (span.0 < groups[at].0 && groups[at].1 < span.1))
                })
            };
            let inside = guarded
                .iter()
                .any(|&(at, _)| at.is_some_and(|at| within(at) && !in_cte(at)));
            derived.insert((scope(open), alias, inside));
        }
        if !reads_guarded {
            return false;
        }
        self.locks.captures_iter(sql).any(|lock| {
            let at = scope(lock.get(0).expect("lock match").start());
            let Some(of) = lock.get(1) else {
                // Without OF the lock takes every table its SELECT reads, a derived table's too.
                return guarded.iter().any(|&(scope, _)| scope == at)
                    || derived.iter().any(|&(scope, _, inside)| scope == at && inside);
            };
            of.as_str().split(',').map(str::trim).any(|target| {
                // A target the scan cannot resolve in the lock's own SELECT counts as a dependency.
                guarded.contains(&(at, target))
                    || derived.contains(&(at, target, true))
                    || !(other.contains(&(at, target)) || derived.contains(&(at, target, false)))
            })
        })
    }

    /// The alias after a relation or derived table that ends at `end`, if one follows.
    fn alias_after<'s>(&self, sql: &'s str, end: usize) -> Option<&'s str> {
        self.alias
            .captures(sql.get(end..)?)
            .and_then(|alias| alias.get(1))
            .map(|alias| alias.as_str())
            .filter(|alias| is_table_alias(alias))
    }

    fn source_locks(&self, source: &str) -> Vec<(usize, String)> {
        self.literals
            .captures_iter(source)
            .filter_map(|token| {
                let literal = token.name("sql")?;
                let sql = literal
                    .as_str()
                    .trim_start_matches(['r', '#', '"'])
                    .trim_end_matches(['#', '"'])
                    .replace("\\\n", " ")
                    .replace("\\\"", "")
                    .replace('"', "")
                    .to_ascii_lowercase();
                let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                self.locks_dependencies(&sql).then(|| {
                    (
                        source[..literal.start()].bytes().filter(|&c| c == b'\n').count() + 1,
                        sql,
                    )
                })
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
                Some((
                    source[..literal.start()].bytes().filter(|&c| c == b'\n').count() + 1,
                    *key,
                ))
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
                if name == PRIMITIVE {
                    continue;
                }
                let source = fs::read_to_string(&path)?;
                for (line, key) in self.advisory_keys(&source) {
                    violations.push(format!("{name}:{line}: the {key} advisory lock"));
                }
                for (line, sql) in self.source_locks(&source) {
                    let audit = audited_lock(&name, &sql);
                    if !audit.is_some_and(|index| audited.insert(index)) {
                        violations.push(format!("{name}:{line}: {sql}"));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The spans (open, close) of the balanced parenthesized groups in `sql` outside quoted values, ordered
/// by where they open, so an enclosing group comes before the groups inside it.
fn groups(sql: &str) -> Vec<(usize, usize)> {
    let mut open = Vec::new();
    let mut spans = Vec::new();
    // A parenthesis inside a quoted value is not SQL syntax; a doubled quote stays inside the value.
    let mut quoted = false;
    for (at, c) in sql.char_indices() {
        match c {
            '\'' => quoted = !quoted,
            _ if quoted => {}
            '(' => open.push(at),
            ')' => {
                if let Some(start) = open.pop() {
                    spans.push((start, at));
                }
            }
            _ => {}
        }
    }
    spans.sort_unstable();
    spans
}

/// `sql` with the inside of every quoted value blanked, byte for byte; a doubled quote stays inside.
fn blank_quoted(sql: &str) -> String {
    let mut quoted = false;
    let mut out = String::with_capacity(sql.len());
    for c in sql.chars() {
        if c == '\'' {
            quoted = !quoted;
            out.push(c);
        } else if quoted {
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
        } else {
            out.push(c);
        }
    }
    out
}

/// The audited exception for this exact statement in this file, if there is one.
fn audited_lock(file: &str, sql: &str) -> Option<usize> {
    AUDITED
        .iter()
        .position(|(audited_file, audited_sql)| file == *audited_file && sql == *audited_sql)
}

// A bare table name can be followed by SQL syntax instead of an alias.
fn is_table_alias(word: &str) -> bool {
    !matches!(
        word,
        "cross"
            | "except"
            | "fetch"
            | "for"
            | "full"
            | "group"
            | "having"
            | "inner"
            | "intersect"
            | "join"
            | "left"
            | "limit"
            | "natural"
            | "offset"
            | "on"
            | "order"
            | "right"
            | "union"
            | "using"
            | "where"
            | "window"
    )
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
        "Take these locks through lock_set.rs (a plan in review_locks.rs). Use FOR ... OF <alias> to identify the target:\n{}",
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
fn lock_scan_checks_join_aliases_and_multiline_clauses() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r###"
        // "select id from candidate_row for update"
        let _ = r#"SELECT d.id FROM "document" d
            FOR
            NO KEY UPDATE OF d"#;
        let _ = "select id from candidate_row for share";
        let _ = "select id from imaging_import for key share";
        let _ = "select r.id from review_item r join source s on s.id = r.ref_id for update of r";
        let _ = "select s.id from review_item r join source s on s.id = r.ref_id for update of s";
    "###;
    assert_eq!(scan.source_locks(source).len(), 4);
    Ok(())
}

#[test]
fn lock_scan_uses_the_explicit_target_and_leaves_interpolated_clauses_to_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let _ = "select document.id from document d join source document on document.id = d.source_id for update of document";
        let _ = "select i.id from source_item i where exists (select 1 from document d where d.id = i.document_id) for update of i";
        let _ = "select i.id from source_item i where exists (select 1 from document d where d.id = i.document_id){lock_items}";
        let _ = "select s.id from review_item r, source s where s.id = r.ref_id for update of s";
        let _ = "select document.id from (select id from source) document for update of document";
        let _ = "select r.id from document join review_item r on r.document_id = document.id for update of r";
        let _ = "select s.id from (select d.id from document d) x join source s on s.id = x.id for update of s";
    "#;
    let locks = scan.source_locks(source);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert!(locks[0].1.ends_with("for update of r"), "{locks:?}");
    Ok(())
}

#[test]
fn lock_scan_leaves_a_cte_body_and_quoted_parentheses_out_of_the_outer_lock() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        let _ = "select q.id from (with ids as (select id from document) select id from profile) q for update";
        let _ = "with ids as (select id from document) select id from profile for update";
        let _ = "select p.id from profile p where p.name <> '(select id from document)' for update";
    "#;
    let locks = scan.source_locks(source);
    assert!(locks.is_empty(), "{locks:?}");
    Ok(())
}

#[test]
fn an_advisory_key_of_the_lock_order_outside_the_primitive_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let source = r#"
        // "ownhealth.blob:" in a comment is not a lock
        let _ = format!("ownhealth.blob:{}:{}", profile.simple(), sha);
        let _ = "select pg_advisory_xact_lock(hashtext('ownhealth.blob_copy'))";
        let _ = "ownhealth.mail_move";
    "#;
    let keys: Vec<_> = scan.advisory_keys(source).into_iter().map(|(_, key)| key).collect();
    assert_eq!(keys, ["ownhealth.blob:", "ownhealth.blob_copy"]);
    Ok(())
}

#[test]
fn lock_scan_rejects_comma_joins_guarded_subqueries_and_only() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let probes = [
        "select r.id from source s, review_item r where r.ref_id = s.id for update",
        "select r.id from document d,review_item r where r.document_id = d.id for update of r",
        "select x.id from (select id from candidate_row where id = $1) x for update of x",
        "select id from only document where id = $1 for update",
        "select d.id from only (public.document) d for update of d",
        // The target is the outer q, a derived table over a document; the inner q is a source.
        "select q.id from (select d.id from document d join source q on q.id = d.source_id) q for update of q",
        "select q.id from (select d.id from (select id, source_id from document) d) q for update",
        // The main SELECT after a WITH in a derived table is what the outer lock takes.
        "select q.id from (with ids as (select id from source) select id from document) q for update",
        // Parentheses inside quoted values do not open a scope.
        "select '(' from document d where d.filename <> ')' for update",
        "select id from document where filename = 'it''s (x' for update",
    ];
    let missed = probes
        .into_iter()
        .filter(|probe| scan.source_locks(&format!("{probe:?}")).is_empty())
        .collect::<Vec<_>>();
    assert!(missed.is_empty(), "missed locking reads: {missed:?}");
    Ok(())
}

#[test]
fn an_audited_lock_with_another_lock_in_its_statement_needs_review() -> anyhow::Result<()> {
    let scan = Scan::new()?;
    let (file, audited) = AUDITED
        .iter()
        .find(|(file, _)| *file == "ownhealth-devices/src/cgm_csv.rs")
        .expect("the CGM export lock is audited");
    let found = scan.source_locks(&format!("{audited:?}"));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(audited_lock(file, &found[0].1).is_some(), "{found:?}");
    // The same statement with a review item locked in a scalar subquery keeps the audited suffix.
    let widened = audited.replacen(
        "select profile_id,",
        "select (select id from review_item where document_id = $1 for update) as item, profile_id,",
        1,
    );
    let found = scan.source_locks(&format!("{widened:?}"));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0]
            .1
            .ends_with(audited.rsplit_once(" from ").map_or("", |(_, tail)| tail))
    );
    assert_eq!(audited_lock(file, &found[0].1), None, "{found:?}");
    Ok(())
}
