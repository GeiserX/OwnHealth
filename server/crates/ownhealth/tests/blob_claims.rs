//! Three rules of the blob store. Each holds by construction; this file checks that the construction
//! stays whole.
//!
//! - No blob bytes without a claim. Every writer of the store (`put_*`, `rekey`, `land`, `place`)
//!   takes a `blobs::Claim`, which only a claim of the transaction makes. The writers that hold none
//!   use the audited escape `Claim::unclaimed(reason)`, and `ESCAPES` lists each one with its reason:
//!   a new escape, or a new reason, fails here until it is reviewed.
//! - One definition of who holds a blob: `blobs::holders`, built from `BLOB_COLUMNS` and the job
//!   payload shapes. Every registered job kind is either in `JOB_BLOBS`, with the shapes its payload
//!   names a file in, or in `JOBS_WITHOUT_BLOBS`, with the reason it names none. The query sees a live
//!   job of every listed kind and shape.
//! - Only `blobs` unlinks a file of the store: through `unlink_unheld`, which reads the holders
//!   under the removal claim, or the seal job's `retire_plain`. The raw unlinks are private.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use ownhealth_core::blobs::{JOB_BLOBS, JOBS_WITHOUT_BLOBS, JobBlob, holders};
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::jobs::{EnqueueOptions, enqueue, registered_kinds};
use ownhealth_core::testing::TestDb;
use regex::Regex;
use serde_json::{Value, json};

/// Every write of blob bytes without a claim: the file, the reason, and how many calls give it.
const ESCAPES: &[(&str, &str, usize)] = &[
    ("ownhealth-core/src/testing.rs", "a test writes into its own store", 5),
    (
        "ownhealth-genome/src/synthetic.rs",
        "demo seed: a new household that no other transaction sees",
        3,
    ),
    (
        "ownhealth-inbox/src/email/mod.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ingest-structured/examples/measure_memory.rs",
        "a memory measurement in a throwaway store",
        1,
    ),
    (
        "ownhealth-ingest-structured/src/demo.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ingest-structured/src/shl_receive.rs",
        "a Smart Health Link's encrypted files, kept across its approval round trip: no row names them",
        1,
    ),
    (
        "ownhealth-ocr/src/demo.rs",
        "demo seed: a new household that no other transaction sees",
        1,
    ),
    (
        "ownhealth-ops/src/backup.rs",
        "a restore into a store that nothing reads yet",
        1,
    ),
    (
        "ownhealth-ops/src/demo_base.rs",
        "demo seed: a new household that no other transaction sees",
        3,
    ),
];

/// The one caller of `BlobStore::retire_plain` outside `blobs`.
const RETIRES_PLAIN: &str = "ownhealth-ops/src/seal.rs";
const BLOBS: &str = "ownhealth-core/src/blobs.rs";

/// The folders of each crate this file reads, the same as `tests/review_lock_guard.rs` reads.
const SOURCE_DIRS: &[&str] = &["src", "examples"];

/// The non-test Rust sources of every crate (`src`, `examples`), by path under `crates/`, with each
/// `#[cfg(test)]` item cut out ([`without_test_items`]).
fn sources() -> Result<BTreeMap<String, String>> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate lives under server/crates");
    let mut out = BTreeMap::new();
    let mut dirs = Vec::new();
    for entry in fs::read_dir(crates)? {
        let dir = entry?.path();
        dirs.extend(SOURCE_DIRS.iter().map(|sub| dir.join(sub)));
    }
    while let Some(dir) = dirs.pop() {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "tests") {
                    dirs.push(path);
                }
                continue;
            }
            let name = path.strip_prefix(crates)?.to_string_lossy().into_owned();
            if !name.ends_with(".rs") || name.ends_with("/tests.rs") {
                continue;
            }
            out.insert(name, without_test_items(&fs::read_to_string(&path)?));
        }
    }
    Ok(out)
}

/// `source` with each item under `#[cfg(test)]` cut out, and only that item: a test module, function or
/// impl, to its closing brace (strings, chars and comments inside it skipped) or its `;`. The code after
/// it stays in view.
fn without_test_items(source: &str) -> String {
    let attribute = Regex::new(r"#\[cfg\(test\)\]").expect("a valid pattern");
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    let mut from = 0;
    while let Some(found) = attribute.find_at(source, from) {
        if found.start() < last {
            from = found.end();
            continue;
        }
        out.push_str(&source[last..found.start()]);
        let end = item_end(bytes, found.end());
        last = end;
        from = end;
    }
    out.push_str(&source[last..]);
    out
}

/// Just past the item that starts at `at`: its body's closing brace, or its `;` when it has no body.
fn item_end(bytes: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    let mut i = at;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut nested = 0usize;
                while i < bytes.len() {
                    if bytes[i..].starts_with(b"/*") {
                        nested += 1;
                        i += 2;
                    } else if bytes[i..].starts_with(b"*/") {
                        nested -= 1;
                        i += 2;
                        if nested == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'"' => {
                // a raw string's hashes before it: `r#"...`, closed by `"#`
                let hashes = bytes[..i].iter().rev().take_while(|&&c| c == b'#').count();
                let raw = i >= hashes + 1 && bytes[i - hashes - 1] == b'r';
                i += 1;
                if raw {
                    let close: Vec<u8> = std::iter::once(b'"').chain(std::iter::repeat_n(b'#', hashes)).collect();
                    while i < bytes.len() && !bytes[i..].starts_with(&close) {
                        i += 1;
                    }
                    i += close.len();
                } else {
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                    i += 1;
                }
                continue;
            }
            // a char literal ('{', '\'', '\u{7b}'); a lifetime or label has no closing quote nearby
            b'\'' => {
                let rest = &bytes[i + 1..];
                let len = if rest.first() == Some(&b'\\') {
                    rest.iter().skip(2).position(|&c| c == b'\'').map(|at| at + 3)
                } else {
                    // the length of one UTF-8 character, read from its first byte
                    let c = match rest.first() {
                        Some(&b) if b >= 0xF0 => 4,
                        Some(&b) if b >= 0xE0 => 3,
                        Some(&b) if b >= 0xC0 => 2,
                        _ => 1,
                    };
                    (rest.get(c) == Some(&b'\'')).then_some(c + 1)
                };
                i += 1 + len.unwrap_or(0);
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            b';' if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The escapes of `sources`: (file, reason) to count. Every use of the word `unclaimed` outside a
/// comment line and its definition counts, whatever path or alias names it: a call whose reason is not a
/// string literal, or a use that is no call (a function pointer), counts under the reason
/// "not a literal", which no entry has.
fn escapes(sources: &BTreeMap<String, String>) -> Result<BTreeMap<(String, String), usize>> {
    let word = Regex::new(r"\bunclaimed\b")?;
    // a comment line; a comment after code stays, so a mention there counts too
    let comment = Regex::new(r"(?m)^\s*//.*$")?;
    let literal = Regex::new(r#"^\s*\(\s*"((?:[^"\\]|\\.)*)"\s*,?\s*\)"#)?;
    let mut out = BTreeMap::new();
    for (file, source) in sources {
        let code = comment.replace_all(source, "");
        for found in word.find_iter(&code) {
            if code[..found.start()].trim_end().ends_with("fn") {
                continue;
            }
            let reason = literal
                .captures(&code[found.end()..])
                .map_or_else(|| "not a literal".to_string(), |c| c[1].to_string());
            *out.entry((file.clone(), reason)).or_insert(0) += 1;
        }
    }
    Ok(out)
}

#[test]
fn only_the_audited_writers_write_blob_bytes_without_a_claim() -> Result<()> {
    let found = escapes(&sources()?)?;
    let audited: BTreeMap<(String, String), usize> = ESCAPES
        .iter()
        .map(|(file, reason, n)| (((*file).to_string(), (*reason).to_string()), *n))
        .collect();
    assert_eq!(
        found, audited,
        "a write without a claim (Claim::unclaimed) changed: claim the bytes in the transaction that names \
         them (blobs::claim_writes, store_claimed, a lock plan), or review the escape and list it in ESCAPES"
    );
    Ok(())
}

#[test]
fn the_escape_scan_sees_a_new_escape_and_a_changed_reason() -> Result<()> {
    let mut sources = BTreeMap::new();
    sources.insert(
        "a.rs".to_string(),
        "store.write_bytes(&Claim::unclaimed(\"why\"), o, b)?;\nstore.write_bytes(&blobs::Claim::unclaimed(\n    \"why\",\n), o, b)?;\nlet c = Claim::unclaimed(REASON);\n// Claim::unclaimed(\"in a comment\") is none\nuse blobs::Claim as C;\nlet d = C::unclaimed(\"why\");\nlet f = Claim::unclaimed;\npub const fn unclaimed(reason: &str) {}".to_string(),
    );
    let found = escapes(&sources)?;
    assert_eq!(found.get(&("a.rs".to_string(), "why".to_string())), Some(&3));
    assert_eq!(found.get(&("a.rs".to_string(), "not a literal".to_string())), Some(&2));
    assert_eq!(found.values().sum::<usize>(), 5, "{found:?}");
    Ok(())
}

/// A test item is cut out alone: code after an inline test module is still read, braces in its strings,
/// chars and comments do not end it early, and an escape a macro wraps counts too.
#[test]
fn the_escape_scan_reads_past_a_test_module_and_into_macros() -> Result<()> {
    let source = r##"
fn before() {}
#[cfg(test)]
mod tests {
    fn t() {
        let a = "}";
        let b = r#"} {"#;
        let c = '}';
        // }
        /* } */
        store.put_bytes(o, b);
    }
}
#[cfg(test)]
use something::Else;
fn after<'a>(x: &'a str) -> char {
    store.write_bytes(&Claim::unclaimed("after a test module"), o, b);
    '{'
}
macro_rules! write_unclaimed {
    ($why:expr) => {
        store.write_bytes(&Claim::unclaimed($why), o, b)
    };
}
"##;
    let mut sources = BTreeMap::new();
    sources.insert("a.rs".to_string(), without_test_items(source));
    let found = escapes(&sources)?;
    let expected: BTreeMap<(String, String), usize> = [
        (("a.rs".to_string(), "after a test module".to_string()), 1),
        (("a.rs".to_string(), "not a literal".to_string()), 1),
    ]
    .into_iter()
    .collect();
    assert_eq!(found, expected);
    Ok(())
}

/// No source builds an identifier out of view (`paste!`, `concat_idents!`): the escape scan reads the
/// word `unclaimed`, and a macro that pastes it together would hide a write without a claim.
#[test]
fn no_source_pastes_identifiers_together() -> Result<()> {
    let pasting = Regex::new(r"\b(?:paste|concat_idents)\s*!|\bpaste::")?;
    let found: Vec<String> = sources()?
        .iter()
        .flat_map(|(file, source)| {
            pasting
                .find_iter(source)
                .map(move |hit| format!("{file}: {}", hit.as_str()))
        })
        .collect();
    assert!(found.is_empty(), "{found:#?}");
    assert_eq!(SOURCE_DIRS, ["src", "examples"]);
    Ok(())
}

/// The writers without a claim (`put_bytes`, `put_reader`, `put_async`, `put_file`, `rekey`) live in
/// `ownhealth_core::testing`, for tests: no other source calls one, so production code writes only
/// through a claim it names.
#[test]
fn only_tests_call_the_writers_without_a_claim() -> Result<()> {
    let call = Regex::new(r"\.(?:put_bytes|put_reader|put_async|put_file|rekey)\s*\(")?;
    let found: Vec<String> = sources()?
        .iter()
        .filter(|(file, _)| file.as_str() != "ownhealth-core/src/testing.rs")
        .flat_map(|(file, source)| {
            call.find_iter(source)
                .map(move |hit| format!("{file}: {}", hit.as_str()))
        })
        .collect();
    assert!(found.is_empty(), "call the claimed writer instead: {found:#?}");
    Ok(())
}

#[test]
fn only_blobs_unlinks_a_file_of_the_store() -> Result<()> {
    let sources = sources()?;
    let raw = Regex::new(r"\.(?:unlink|unlink_owned|remove_plain|remove_sealed)\s*\(")?;
    let retire = Regex::new(r"\.retire_plain\s*\(")?;
    let mut found = Vec::new();
    for (file, source) in &sources {
        if file == BLOBS {
            continue;
        }
        for hit in raw.find_iter(source) {
            found.push(format!("{file}: {}", hit.as_str()));
        }
        if file != RETIRES_PLAIN {
            for hit in retire.find_iter(source) {
                found.push(format!("{file}: {}", hit.as_str()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "a file of the store goes only through blobs::unlink_unheld (or the seal job's retire_plain): {found:#?}"
    );
    // The raw unlinks are private to `blobs`, so no other crate can call them.
    let public =
        Regex::new(r"\bpub(?:\([a-z]+\))?\s+(?:async\s+)?fn\s+(unlink|unlink_owned|remove_plain|remove_sealed)\b")?;
    let blobs = &sources[BLOBS];
    let public: Vec<_> = public.captures_iter(blobs).map(|c| c[1].to_string()).collect();
    assert!(public.is_empty(), "a raw unlink of the store is public: {public:?}");
    assert!(
        blobs.contains("pub async fn unlink_unheld("),
        "blobs::unlink_unheld is the way a file goes"
    );
    Ok(())
}

#[test]
fn every_job_kind_says_whether_its_payload_names_a_file() {
    ownhealth::register_lanes();
    let registered: BTreeSet<String> = registered_kinds().into_iter().collect();
    let with: BTreeSet<String> = JOB_BLOBS.iter().map(|(kind, _)| (*kind).to_string()).collect();
    let without: BTreeSet<String> = JOBS_WITHOUT_BLOBS.iter().map(|(kind, _)| (*kind).to_string()).collect();
    assert!(
        with.is_disjoint(&without),
        "a kind is in both lists: {:?}",
        with.intersection(&without)
    );
    let listed: BTreeSet<String> = with.union(&without).cloned().collect();
    assert_eq!(
        registered, listed,
        "a job kind is not in blobs::JOB_BLOBS (with the payload shapes that name its files) or in \
         blobs::JOBS_WITHOUT_BLOBS (with the reason it names none)"
    );
}

/// A payload of `kind` that names `sha` the way `shape` does.
fn payload(profile: uuid::Uuid, shape: &JobBlob, sha: &str) -> Value {
    let mut payload = json!({"profile_id": profile.to_string(), "household_id": uuid::Uuid::nil().to_string()});
    match shape {
        JobBlob::Field(key) => payload[*key] = json!(sha),
        JobBlob::ObjectValues(key) => payload[*key] = json!({"Alex Rivera.vcf.gz.tbi": sha}),
    }
    payload
}

#[tokio::test]
async fn the_holders_query_sees_a_live_job_of_every_kind_that_names_a_file() -> Result<()> {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let family = create_rivera_family(&mut conn, "Rivera").await?;
    let (alex, sam) = (family.profile("alex"), family.profile("sam"));
    let mut seen = 0;
    for (n, (kind, shapes)) in JOB_BLOBS.iter().enumerate() {
        for (m, shape) in shapes.iter().enumerate() {
            // A file of its own for each case, upper case as a payload may write it.
            let sha = format!("{:02x}{:02x}", n, m).repeat(16).to_ascii_uppercase();
            let before = holders(&mut conn, Some(alex), &sha).await?;
            assert!(!before.any, "{kind} {shape:?}: held before its job");
            let key = format!("{kind}:{n}:{m}");
            let id = enqueue(
                &mut conn,
                kind,
                &payload(alex, shape, &sha),
                EnqueueOptions::dedupe(&key),
            )
            .await?
            .expect("a new job");
            let held = holders(&mut conn, Some(alex), &sha).await?;
            assert!(
                held.mine && held.any,
                "{kind} {shape:?}: a queued job's file is not held: {held:?}"
            );
            let other = holders(&mut conn, Some(sam), &sha).await?;
            assert!(!other.mine && other.any, "{kind} {shape:?}: {other:?}");
            assert!(holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}");
            sqlx::query("update job set state = 'running' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(
                holders(&mut conn, Some(alex), &sha).await?.mine,
                "{kind} {shape:?}: running"
            );
            // A job whose upload was released holds nothing, nor does a finished one.
            sqlx::query("update job set payload = payload || '{\"upload_released\": true}' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(!holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}: released");
            sqlx::query("update job set state = 'done', payload = payload - 'upload_released' where id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            assert!(!holders(&mut conn, None, &sha).await?.any, "{kind} {shape:?}: done");
            seen += 1;
        }
    }
    assert!(seen >= JOB_BLOBS.len(), "every kind has a shape");
    Ok(())
}
