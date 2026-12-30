//! May a doctor summary that is still open hold an old value?
//!
//! ```text
//! GET /api/profiles/{p}/summary/{print}/check     read:summary, no step-up -> {may_be_outdated}
//! ```
//!
//! A printed summary is a PDF made at one moment. The answer to `POST summary.pdf` carries an opaque
//! reference in the header [`HEADER`], and this route takes it back. The reference names the audit row
//! that the print writes anyway, with the source ids and the records on the sheet. Only the person who
//! made the print can use it, on the same profile.
//!
//! `may_be_outdated` is true when a value printed on that sheet was corrected or withdrawn after the
//! print. A new record is not a correction and does not count. The answer covers only the records that
//! the caller's own grant opens now, each with every later version of it. For any other record the answer
//! is the same as for one with no correction. Records that share a source are judged one by one, and one
//! that the sheet does not show does not count. A flag, a calculated value or a rule row names its source
//! and no record, so there every record of that source counts.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use chrono::{DateTime, Utc};
use ownhealth_core::access::{Permission, Principal, majority, today_utc};
use ownhealth_core::audit::write_audit_at;
use ownhealth_core::citation_state::{MovedRecord, moved_records};
use ownhealth_core::lifecycle::{closed_versions, versions_from};
use ownhealth_core::observations::category_scope;
use ownhealth_core::records::KINDS;
use ownhealth_core::{Result, Runtime};
use ownhealth_genome::{Gate, gate_for, withheld_reason};
use ownhealth_mcp::gate::{GenomeGate, Why, hidden_reasons};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::auth::{R, ok};
use super::status::event;
use crate::error::ApiError;
use crate::extract::Caller;

/// The response header of a print that carries its reference.
pub(super) const HEADER: &str = "x-ownhealth-summary";
/// The `tool` of the audit row that a print writes.
pub(super) const PRINT: &str = "POST /api/profiles/{p}/summary.pdf";
const CHECK: &str = "GET /api/profiles/{p}/summary/{print}/check";

/// The most marks one reference carries: the header and the path of the check stay near 2 KB. One
/// imported file can be the source of any number of records, so the sheet alone sets no limit. A
/// change left out at the print reads as a new one: such a summary always says "may be out of date",
/// also when it is made again, and never stays silent about a change.
const MAX_MARKS: usize = 256;
/// The length of one mark, in hex digits.
const MARK: usize = 8;

/// The records behind each of `src_ids` that were corrected or withdrawn, as far as this caller may
/// know, each as a short mark. Another change of the same record gives another mark.
///
/// One source can stand behind several records, so a sheet can print a source that is already in this
/// list. The print keeps those marks in its reference, and the check counts only marks that are new.
/// A mark goes away when the caller loses access to the newest version, and that says nothing.
///
/// `only` names the printed records of a source ([`printed_records`]). The print leaves it empty: a mark
/// more in its reference changes no answer.
pub(super) async fn moved(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    genome: &Gate,
    src_ids: &[String],
    only: &HashMap<&str, HashSet<&str>>,
) -> Result<HashMap<String, BTreeSet<String>>> {
    let cited: Vec<&str> = src_ids.iter().map(String::as_str).collect();
    let mut found = moved_records(&mut *conn, &cited).await?;
    found.retain(|id, records| {
        if let Some(printed) = only.get(id.as_str()) {
            records.retain(|r| printed.contains(r.id.as_str()));
        }
        !records.is_empty()
    });
    let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
    if !found.is_empty() {
        let asked: BTreeSet<&str> = found
            .iter()
            .flat_map(|(id, records)| records.iter().filter_map(|r| r.newest.as_ref()).chain([id]))
            .map(String::as_str)
            .collect();
        let asked: Vec<&str> = asked.into_iter().collect();
        let open = super::core::own_sources(&mut *conn, principal, &asked).await?;
        let shut: Vec<String> = asked
            .iter()
            .filter(|id| !open.contains(**id))
            .map(|id| String::from(*id))
            .collect();
        let (readable, away) = beside_closed(&mut *conn, perm, genome, &found, &shut).await?;
        // each record by itself: one that is closed neither tells nor hides another
        let opens =
            |r: &MovedRecord, id: &String| open.contains(id) || (readable.contains(&r.id) && !away.contains(id));
        for (id, records) in &found {
            let marks = records
                .iter()
                .filter(|r| opens(r, id) && r.newest.as_ref().is_none_or(|newest| opens(r, newest)))
                .map(record_mark);
            out.entry(id.clone()).or_default().extend(marks);
        }
    }
    // A withdrawn genome finding keeps its row as imported: the withdrawal lives beside it, and the
    // source gate hides the finding from then on. The genome page lists it to the same reader.
    if genome.genome {
        let hidden = |row: &_| withheld_reason(row, genome).is_some();
        let (withdrawn, _) =
            ownhealth_genome::withdrawal::list_withdrawn(&mut *conn, perm.profile.id, genome.minor, hidden).await?;
        for finding in &withdrawn {
            if let Some(id) = finding["src"].as_str().filter(|id| cited.contains(id)) {
                let fact = finding["fact_id"].as_str().unwrap_or_default();
                out.entry(id.to_string())
                    .or_default()
                    .insert(mark(&["genome finding", fact, "withdrawn"]));
            }
        }
    }
    Ok(out)
}

/// The gate closes a source as a whole, so one closed record also closes the others of an imported file.
/// For the sources in `shut` this looks at each record alone. First the rows that the caller reads by
/// the scope and the labels of that record and of every later version. Then the sources that no record
/// opens, such as one whose document was deleted or moved to another profile.
///
/// Only results and clinical records are looked at: for any other table the source decides, as before.
async fn beside_closed(
    conn: &mut PgConnection,
    perm: &Permission,
    genome: &Gate,
    found: &HashMap<String, Vec<MovedRecord>>,
    shut: &[String],
) -> Result<(HashSet<String>, HashSet<String>)> {
    let (mut readable, mut away) = (HashSet::new(), HashSet::new());
    if shut.is_empty() {
        return Ok((readable, away));
    }
    let policy = GenomeGate {
        include_sensitive: genome.sensitive,
        minor: genome.minor,
    };
    let hidden = hidden_reasons(&mut *conn, perm, policy, shut).await?;
    away.extend(
        hidden
            .into_iter()
            .filter(|(_, why)| *why == Why::Foreign)
            .map(|(id, _)| id),
    );
    for table in KINDS.map(|(_, table)| table).into_iter().chain(["observation"]) {
        let rows = found.values().flatten().filter(|r| r.table == table);
        let ids: Vec<Uuid> = rows.filter_map(|r| r.id.parse().ok()).collect();
        let mut closed = closed_versions(&mut *conn, table, &ids, |c| perm.may_read_sensitive(scope_of(c))).await?;
        let versions = versions_from(&mut *conn, table, &ids).await?;
        let unread = versions
            .iter()
            .filter(|v| v.profile_id != perm.profile.id || !perm.has(scope_of(v.category.as_deref())));
        closed.extend(unread.map(|v| v.named));
        readable.extend(ids.iter().filter(|id| !closed.contains(*id)).map(Uuid::to_string));
    }
    Ok((readable, away))
}

/// The read scope of a result by its category, and of a clinical record, which has none.
fn scope_of(category: Option<&str>) -> &'static str {
    category.map_or("read:records", category_scope)
}

/// The mark of one record. The row of the newest version is in it, because a second change can keep the
/// source of the first one.
fn record_mark(r: &MovedRecord) -> String {
    let what = if r.withdrawn { "withdrawn" } else { "corrected" };
    let source = r.newest.as_deref().unwrap_or_default();
    let row = r.newest_row.as_deref().unwrap_or_default();
    mark(&[&r.table, &r.id, what, source, row])
}

/// A digest, so the reference names no record.
fn mark(parts: &[&str]) -> String {
    let digest = Sha256::digest(parts.join(" ").as_bytes());
    format!(
        "{:08x}",
        u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
    )
}

/// The marks of the printed sources, each once.
fn marks<'a>(printed: &[String], moved: &'a HashMap<String, BTreeSet<String>>) -> BTreeSet<&'a str> {
    printed
        .iter()
        .filter_map(|id| moved.get(id))
        .flatten()
        .map(String::as_str)
        .collect()
}

/// The reference of a print: the id of its audit row, then `-` and the marks of what was already
/// corrected or withdrawn when the sheet was read, at most [`MAX_MARKS`] of them.
pub(super) fn reference(audit_id: i64, printed: &[String], moved: &HashMap<String, BTreeSet<String>>) -> String {
    let marks: String = marks(printed, moved).into_iter().take(MAX_MARKS).collect();
    if marks.is_empty() {
        audit_id.to_string()
    } else {
        format!("{audit_id}-{marks}")
    }
}

fn parse(reference: &str) -> Option<(i64, HashSet<&str>)> {
    let Some((audit_id, marks)) = reference.split_once('-') else {
        return Some((reference.parse().ok()?, HashSet::new()));
    };
    let whole = !marks.is_empty() && marks.len().is_multiple_of(MARK) && marks.len() <= MAX_MARKS * MARK;
    // every byte is one hex digit, so each cut is at a character
    if !whole || !marks.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let known = (0..marks.len()).step_by(MARK).map(|at| &marks[at..at + MARK]).collect();
    Some((audit_id.parse().ok()?, known))
}

/// The records that a sheet shows of each source, from the ids of its audit row (`SummaryPdf::records`). A
/// source without an entry stands for all of its records, as on every print from before these were kept.
fn printed_records(resource_ids: &[String]) -> HashMap<&str, HashSet<&str>> {
    let mut out: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (src, record) in resource_ids.iter().filter_map(|id| id.split_once('/')) {
        out.entry(src).or_default().insert(record);
    }
    out
}

/// What the activity log tells of the ids of a row. The row of a print also keeps its records, for this check
/// alone, so every reader of the log gets the rest.
pub(super) fn without_printed_records(tool: Option<&str>, resource_ids: &mut Vec<String>) {
    if tool == Some(PRINT) {
        resource_ids.retain(|id| !id.contains('/'));
    }
}

/// A malformed reference, another person's print and another profile's print all get this answer.
fn unknown() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", "Unknown summary.")
}

async fn check(State(rt): State<Runtime>, Caller(p): Caller, Path((profile, print)): Path<(String, String)>) -> R {
    // the sources and the gate that hides them, from one snapshot
    let mut tx = ownhealth_rules::summary::begin_read(&rt.pool).await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    // as the print: the caller's own grant only, so a check is never an emergency use
    let perm = super::break_glass::own(
        Caller(p.clone())
            .require(&mut tx, &profile, Some("read:summary"), None)
            .await?,
        "read:summary",
        "Emergency access cannot check a printed summary.",
    )?;
    let (audit_id, known) = parse(&print).ok_or_else(unknown)?;
    type Print = (Option<Vec<String>>, Option<Vec<String>>);
    let row: Option<Print> = sqlx::query_as(
        "select src_ids, resource_ids from audit_event where id = $1 and actor_kind = $2 and actor_id = $3 \
         and profile_id = $4 and action = 'export' and tool = $5",
    )
    .bind(audit_id)
    .bind(p.actor_kind())
    .bind(p.user_id)
    .bind(perm.profile.id)
    .bind(PRINT)
    .fetch_optional(&mut *tx)
    .await?;
    let (printed, records) = row.ok_or_else(unknown)?;
    let (printed, records) = (printed.unwrap_or_default(), records.unwrap_or_default());
    let age = majority(&mut tx, perm.profile.household_id).await?;
    let genome = gate_for(&perm, "ui", today_utc(), age)?;
    let moved = moved(&mut tx, &p, &perm, &genome, &printed, &printed_records(&records)).await?;
    tx.commit().await?;
    let outdated = marks(&printed, &moved).iter().any(|mark| !known.contains(mark));
    let mut e = event(&p, perm.profile.id, CHECK);
    e.resource_type = Some("summary".into());
    // the audit chain links a row only from a READ COMMITTED transaction
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, &e, Some(read_at)).await?;
    tx.commit().await?;
    ok(json!({"may_be_outdated": outdated}))
}

pub fn router() -> Router<Runtime> {
    Router::new().route("/profiles/{p}/summary/{print}/check", get(check))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved_by(marks: &[(&str, &[&str])]) -> HashMap<String, BTreeSet<String>> {
        marks
            .iter()
            .map(|(id, marks)| (id.to_string(), marks.iter().map(|m| m.to_string()).collect()))
            .collect()
    }

    #[test]
    fn a_reference_comes_back_as_it_was_made() {
        let printed = ["src_a", "src_b", "src_c"].map(String::from);
        assert_eq!(reference(41, &printed, &HashMap::new()), "41");
        assert_eq!(parse("41"), Some((41, HashSet::new())));
        let moved = moved_by(&[
            ("src_a", &["0000000b", "0000000a"]),
            ("src_c", &["0000000a", "0000000c"]),
            ("src_not_printed", &["0000000d"]),
        ]);
        let made = reference(41, &printed, &moved);
        assert_eq!(made, "41-0000000a0000000b0000000c");
        assert_eq!(
            parse(&made),
            Some((41, HashSet::from(["0000000a", "0000000b", "0000000c"])))
        );
        for bad in [
            "",
            "x",
            "41-",
            "41-2",
            "41-0000000",
            "41-0000000x",
            "41-000000é",
            "x-0000000a",
            "-41",
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_part_of_a_change_gives_another_mark() {
        let record = |table: &str, id: &str, withdrawn, newest: Option<&str>, row: Option<&str>| MovedRecord {
            table: table.into(),
            id: id.into(),
            withdrawn,
            newest: newest.map(String::from),
            newest_row: row.map(String::from),
        };
        let first = record_mark(&record("allergy", "1", false, Some("src_b"), Some("2")));
        assert_eq!(first.len(), MARK);
        assert_eq!(
            first,
            record_mark(&record("allergy", "1", false, Some("src_b"), Some("2")))
        );
        for other in [
            record("condition", "1", false, Some("src_b"), Some("2")),
            record("allergy", "3", false, Some("src_b"), Some("2")),
            record("allergy", "1", true, Some("src_b"), Some("2")),
            record("allergy", "1", false, Some("src_c"), Some("2")),
            record("allergy", "1", false, None, Some("2")),
            record("allergy", "1", false, Some("src_b"), Some("3")),
        ] {
            assert_ne!(first, record_mark(&other), "{other:?}");
        }
        // without a source the row alone tells two versions apart
        let bare = |row| record_mark(&record("allergy", "1", false, None, Some(row)));
        assert_ne!(bare("2"), bare("3"));
    }

    #[test]
    fn a_reference_has_a_length_limit_and_what_it_leaves_out_counts_as_new() {
        let printed = ["src_a".to_string()];
        let with = |n: usize| HashMap::from([(printed[0].clone(), (0..n).map(|i| format!("{i:08x}")).collect())]);
        let new = |n: usize| {
            let (moved, made) = (with(n), reference(i64::MAX, &printed, &with(n)));
            assert!(made.len() <= 2100, "{n}: {}", made.len());
            let known = parse(&made).map(|(_, known)| known).unwrap_or_default();
            marks(&printed, &moved).iter().filter(|m| !known.contains(*m)).count()
        };
        assert_eq!(new(MAX_MARKS), 0);
        assert_eq!(new(MAX_MARKS + 1), 1);
        assert_eq!(new(5000), 5000 - MAX_MARKS);
        // a longer one was not made here
        assert_eq!(parse(&format!("1-{}", "0000000a".repeat(MAX_MARKS + 1))), None);
    }
}
