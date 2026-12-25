//! What became of the record behind a citation: unchanged, corrected, withdrawn or gone.
//!
//! A citation names one version of a record for good. A correction writes a new row with a source of
//! its own, so the citation still opens the value it was written with. A note, a printed summary or a
//! pasted answer that keeps the citation needs to know that a newer value exists.
//!
//! This module decides nothing about access. [`source_states`] answers for every id it gets, and the
//! `by` ids it returns can lie behind a gate that the cited id does not. The caller passes both, the
//! cited ids and the `by` ids, through the gate of its own surface before it shows anything. When a
//! `by` id is behind that gate, what happened to that version is hidden too.
//!
//! A withdrawn genome finding reads as unchanged here: its row stays as imported, the withdrawal lies
//! beside it, and the source gate hides the finding itself.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::error::Result;
use crate::provenance::{SUPERSEDABLE_FACT_TABLES, resolve_sources};

/// The state of the record behind one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceState {
    /// No record carries this source: a cited page, or a record that was purged.
    NoRecord,
    /// The cited version is still the one in use, or still waits for review.
    Unchanged,
    /// A newer version replaced the cited one. `by` holds the sources of the versions in use now, in
    /// order and without repeats. It is empty when the newer version has no source of its own.
    Corrected { by: Vec<String> },
    /// The record was withdrawn. `by` is empty when it was the cited version itself. Otherwise the
    /// cited version was corrected first, and `by` holds the sources of the withdrawn newest versions.
    Withdrawn { by: Vec<String> },
}

/// The newest version of one record that left the current view.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Newest {
    root: Uuid,
    src_id: Option<String>,
    status: String,
}

/// The state of each known source of `src_ids`. An unknown id is missing from the answer.
///
/// The number of queries depends on the number of record tables, never on the number of ids.
pub async fn source_states(conn: &mut PgConnection, src_ids: &[&str]) -> Result<HashMap<String, SourceState>> {
    let sources = resolve_sources(&mut *conn, src_ids).await?;
    let mut newest: HashMap<(&'static str, Uuid), Newest> = HashMap::new();
    for table in SUPERSEDABLE_FACT_TABLES {
        let roots: BTreeSet<Uuid> = sources
            .values()
            .flat_map(|source| &source.facts)
            .filter(|fact| text(fact, "table") == Some(table) && text(fact, "status") == Some("superseded"))
            .filter_map(fact_id)
            .collect();
        if roots.is_empty() {
            continue;
        }
        for row in newest_versions(&mut *conn, table, roots.into_iter().collect()).await? {
            newest.insert((table, row.root), row);
        }
    }
    Ok(sources
        .into_iter()
        .map(|(id, source)| {
            let state = state_of(&id, &source.facts, &newest);
            (id, state)
        })
        .collect())
}

/// The last version after each of `roots`, for the roots that have one. A version that still waits
/// for review replaced nothing yet, and a version on another profile is not this record.
async fn newest_versions(conn: &mut PgConnection, table: &'static str, roots: Vec<Uuid>) -> Result<Vec<Newest>> {
    let sql = format!(
        "with recursive chain(root, id, profile_id, src_id, status, step) as (
           select old.id, next.id, next.profile_id, next.src_id, next.status, 1
           from {table} old join {table} next on next.supersedes = old.id and next.profile_id = old.profile_id
           where old.id = any($1) and next.status <> 'provisional'
           union all
           select chain.root, next.id, next.profile_id, next.src_id, next.status, chain.step + 1
           from chain join {table} next on next.supersedes = chain.id and next.profile_id = chain.profile_id
           where next.status <> 'provisional')
         select distinct on (root) root, src_id, status from chain order by root, step desc, id"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql)).bind(roots).fetch_all(conn).await?)
}

/// One source can stand behind several records. A correction of any of them counts first, then a
/// withdrawal, because the reader has to look again in both cases.
///
/// A comment saved with a value shares the source of the value and has its own versions. An edit of
/// the comment is no change of the value, so a note counts only when nothing else has the source.
fn state_of(src_id: &str, facts: &[Map<String, Value>], newest: &HashMap<(&'static str, Uuid), Newest>) -> SourceState {
    if facts.is_empty() {
        return SourceState::NoRecord;
    }
    let is_note = |fact: &&Map<String, Value>| text(fact, "table") == Some("note");
    let only_notes = facts.iter().all(|fact| is_note(&fact));
    let (mut by, mut withdrawn_by) = (BTreeSet::new(), BTreeSet::new());
    let (mut corrected, mut withdrawn) = (false, false);
    for fact in facts.iter().filter(|fact| only_notes || !is_note(fact)) {
        match text(fact, "status") {
            Some("retracted") => withdrawn = true,
            Some("superseded") => {
                let next = fact_id(fact).and_then(|id| {
                    let table = SUPERSEDABLE_FACT_TABLES
                        .into_iter()
                        .find(|t| text(fact, "table") == Some(*t))?;
                    newest.get(&(table, id))
                });
                match next {
                    // without a source of its own no gate can decide on it, so only the correction counts
                    Some(n) if n.status == "retracted" && n.src_id.is_some() => {
                        withdrawn = true;
                        withdrawn_by.extend(n.src_id.clone());
                    }
                    // the same source stands behind the version in use, so it opens the right value
                    Some(n) if n.src_id.as_deref() == Some(src_id) => {}
                    Some(n) => {
                        corrected = true;
                        by.extend(n.src_id.clone());
                    }
                    None => corrected = true,
                }
            }
            _ => {}
        }
    }
    if corrected {
        SourceState::Corrected {
            by: by.into_iter().collect(),
        }
    } else if withdrawn {
        SourceState::Withdrawn {
            by: withdrawn_by.into_iter().collect(),
        }
    } else {
        SourceState::Unchanged
    }
}

fn text<'a>(fact: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fact.get(key).and_then(Value::as_str)
}

fn fact_id(fact: &Map<String, Value>) -> Option<Uuid> {
    text(fact, "id").and_then(|id| Uuid::parse_str(id).ok())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fact(id: Uuid, status: &str) -> Map<String, Value> {
        fact_in("observation", id, status)
    }

    fn fact_in(table: &str, id: Uuid, status: &str) -> Map<String, Value> {
        let mut fact = Map::new();
        fact.insert("table".into(), json!(table));
        fact.insert("id".into(), json!(id.to_string()));
        fact.insert("status".into(), json!(status));
        fact
    }

    fn after(root: Uuid, src_id: Option<&str>, status: &str) -> ((&'static str, Uuid), Newest) {
        let newest = Newest {
            root,
            src_id: src_id.map(String::from),
            status: status.into(),
        };
        (("observation", root), newest)
    }

    fn corrected(by: &[&str]) -> SourceState {
        SourceState::Corrected {
            by: by.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    fn withdrawn(by: &[&str]) -> SourceState {
        SourceState::Withdrawn {
            by: by.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    #[test]
    fn one_record_gives_its_own_state() {
        let id = Uuid::from_u128(1);
        let none = HashMap::new();
        assert_eq!(state_of("src_a", &[], &none), SourceState::NoRecord);
        for status in ["current", "provisional"] {
            assert_eq!(
                state_of("src_a", &[fact(id, status)], &none),
                SourceState::Unchanged,
                "{status}"
            );
        }
        assert_eq!(state_of("src_a", &[fact(id, "retracted")], &none), withdrawn(&[]));
        // the row says that it was replaced, and no newer row is on file
        assert_eq!(state_of("src_a", &[fact(id, "superseded")], &none), corrected(&[]));
    }

    #[test]
    fn the_newest_version_decides() {
        let id = Uuid::from_u128(1);
        let old = [fact(id, "superseded")];
        let state = |src_id, status| state_of("src_a", &old, &HashMap::from([after(id, src_id, status)]));
        assert_eq!(state(Some("src_b"), "current"), corrected(&["src_b"]));
        assert_eq!(state(None, "current"), corrected(&[]));
        assert_eq!(state(Some("src_b"), "retracted"), withdrawn(&["src_b"]));
        assert_eq!(state(None, "retracted"), corrected(&[]));
        assert_eq!(state(Some("src_a"), "current"), SourceState::Unchanged);
    }

    #[test]
    fn several_records_behind_one_source_give_one_answer() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let newest = HashMap::from([
            after(a, Some("src_z"), "current"),
            after(b, Some("src_b"), "current"),
            after(c, Some("src_z"), "current"),
        ]);
        let facts = [
            fact(a, "superseded"),
            fact(b, "superseded"),
            fact(c, "superseded"),
            fact(Uuid::from_u128(4), "retracted"),
            fact(Uuid::from_u128(5), "current"),
        ];
        assert_eq!(state_of("src_a", &facts, &newest), corrected(&["src_b", "src_z"]));
        assert_eq!(state_of("src_a", &facts[3..], &newest), withdrawn(&[]));
        assert_eq!(state_of("src_a", &facts[4..], &newest), SourceState::Unchanged);
    }

    #[test]
    fn an_edited_comment_is_no_change_of_its_value() {
        let (value, comment) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let newest = HashMap::from([
            (
                ("note", comment),
                Newest {
                    root: comment,
                    src_id: Some("src_comment".into()),
                    status: "current".into(),
                },
            ),
            after(value, Some("src_value"), "current"),
        ]);
        for status in ["superseded", "retracted"] {
            let facts = [fact(value, "current"), fact_in("note", comment, status)];
            assert_eq!(state_of("src_a", &facts, &newest), SourceState::Unchanged, "{status}");
        }
        // controls: the value itself, and a source that only a note has
        let both = [fact(value, "superseded"), fact_in("note", comment, "superseded")];
        assert_eq!(state_of("src_a", &both, &newest), corrected(&["src_value"]));
        assert_eq!(state_of("src_a", &both[1..], &newest), corrected(&["src_comment"]));
    }
}
