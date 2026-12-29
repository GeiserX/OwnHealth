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
use crate::provenance::{ResolvedSrc, SUPERSEDABLE_FACT_TABLES, resolve_sources};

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

/// One record behind a source that was corrected or withdrawn: what [`moved_records`] tells and
/// [`SourceState`] folds into one answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedRecord {
    /// The table and the row of the version that carries the source.
    pub table: String,
    pub id: String,
    /// Withdrawn, or else corrected.
    pub withdrawn: bool,
    /// The source of the newest version. None when the version that carries the source was itself
    /// withdrawn, and when the newest version has no source of its own.
    pub newest: Option<String>,
    /// The row of the newest version. Two versions can share a source, so only this tells them apart.
    /// None when no newer version is on file.
    pub newest_row: Option<String>,
}

/// The newest version of one record that left the current view.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Newest {
    root: Uuid,
    id: Uuid,
    src_id: Option<String>,
    status: String,
    /// The newest version has the source that the replaced one has: it was derived again, not corrected.
    kept: bool,
}

/// The state of each known source of `src_ids`. An unknown id is missing from the answer.
///
/// The number of queries depends on the number of record tables, never on the number of ids.
pub async fn source_states(conn: &mut PgConnection, src_ids: &[&str]) -> Result<HashMap<String, SourceState>> {
    let (sources, newest) = with_newest(conn, src_ids).await?;
    Ok(sources
        .into_iter()
        .map(|(id, source)| {
            let state = state_of(&id, &source.facts, &newest);
            (id, state)
        })
        .collect())
}

/// The records behind each source of `src_ids` that were corrected or withdrawn, one by one. A source
/// with none is missing from the answer.
///
/// [`source_states`] gives one state for a source with several records, so a second change can leave
/// that state as it was. A caller that compares two moments needs the records. A newer version that
/// keeps the source is listed here too: the source opens the value in use, yet that value is another
/// one than before. As there, nothing is decided about access: a record whose `newest` is behind a gate
/// is hidden as a whole.
pub async fn moved_records(conn: &mut PgConnection, src_ids: &[&str]) -> Result<HashMap<String, Vec<MovedRecord>>> {
    let (sources, newest) = with_newest(conn, src_ids).await?;
    Ok(sources
        .into_iter()
        .map(|(id, source)| {
            let moved = moved_of(&source.facts, &newest);
            (id, moved)
        })
        .filter(|(_, moved)| !moved.is_empty())
        .collect())
}

type NewestVersions = HashMap<(&'static str, Uuid), Newest>;

/// The known sources of `src_ids`, and the newest version of each replaced record behind them.
async fn with_newest(
    conn: &mut PgConnection,
    src_ids: &[&str],
) -> Result<(HashMap<String, ResolvedSrc>, NewestVersions)> {
    let sources = resolve_sources(&mut *conn, src_ids).await?;
    let mut newest = NewestVersions::new();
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
    Ok((sources, newest))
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
         select distinct on (chain.root) chain.root, chain.id, chain.src_id, chain.status,
                coalesce(chain.src_id = old.src_id, false) as kept
         from chain join {table} old on old.id = chain.root order by chain.root, chain.step desc, chain.id"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql)).bind(roots).fetch_all(conn).await?)
}

/// One source can stand behind several records. A correction of any of them counts first, then a
/// withdrawal, because the reader has to look again in both cases.
fn state_of(src_id: &str, facts: &[Map<String, Value>], newest: &NewestVersions) -> SourceState {
    if facts.is_empty() {
        return SourceState::NoRecord;
    }
    let (withdrawn, corrected): (Vec<_>, Vec<_>) = moved_of(facts, newest)
        .into_iter()
        // the same source stands behind the version in use, so it opens the right value
        .filter(|m| m.withdrawn || (m.newest.as_deref() != Some(src_id) && !derived_again(m, newest)))
        .partition(|m| m.withdrawn);
    let by = |moved: Vec<MovedRecord>| -> Vec<String> {
        let ids: BTreeSet<String> = moved.into_iter().filter_map(|m| m.newest).collect();
        ids.into_iter().collect()
    };
    if !corrected.is_empty() {
        SourceState::Corrected { by: by(corrected) }
    } else if !withdrawn.is_empty() {
        SourceState::Withdrawn { by: by(withdrawn) }
    } else {
        SourceState::Unchanged
    }
}

/// A result whose newest version keeps the source of its own: the same reading, derived again. A page of a clinical
/// archive that only confirms the result has another source, and it is linked to the newest version too. Only results
/// are derived again, and the link of a relative to an old source is history: there a newer version always counts.
fn derived_again(moved: &MovedRecord, newest: &NewestVersions) -> bool {
    moved.table == "observation"
        && Uuid::parse_str(&moved.id).is_ok_and(|id| newest.get(&("observation", id)).is_some_and(|n| n.kept))
}

/// The records among `facts` that were corrected or withdrawn.
///
/// A comment saved with a value shares the source of the value and has its own versions. An edit of
/// the comment is no change of the value, so a note counts only when nothing else has the source.
fn moved_of(facts: &[Map<String, Value>], newest: &NewestVersions) -> Vec<MovedRecord> {
    let is_note = |fact: &&Map<String, Value>| text(fact, "table") == Some("note");
    let only_notes = facts.iter().all(|fact| is_note(&fact));
    let mut out = Vec::new();
    for fact in facts.iter().filter(|fact| only_notes || !is_note(fact)) {
        let (withdrawn, next) = match text(fact, "status") {
            Some("retracted") => (true, None),
            Some("superseded") => {
                let next = fact_id(fact).and_then(|id| {
                    let table = SUPERSEDABLE_FACT_TABLES
                        .into_iter()
                        .find(|t| text(fact, "table") == Some(*t))?;
                    newest.get(&(table, id))
                });
                // without a source of its own no gate can decide on it, so only the correction counts
                let withdrawn = next.is_some_and(|n| n.status == "retracted" && n.src_id.is_some());
                (withdrawn, next)
            }
            _ => continue,
        };
        out.push(MovedRecord {
            table: text(fact, "table").unwrap_or_default().into(),
            id: text(fact, "id").unwrap_or_default().into(),
            withdrawn,
            newest: next.and_then(|n| n.src_id.clone()),
            newest_row: next.map(|n| n.id.to_string()),
        });
    }
    out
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

    /// The row of the version after `root`.
    fn newer(root: Uuid) -> Uuid {
        Uuid::from_u128(root.as_u128() + 100)
    }

    fn after(root: Uuid, src_id: Option<&str>, status: &str) -> ((&'static str, Uuid), Newest) {
        let newest = Newest {
            root,
            id: newer(root),
            src_id: src_id.map(String::from),
            status: status.into(),
            kept: false,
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

    /// The one state of a source stays as it was when a second record behind it changes; the list of
    /// records does not.
    #[test]
    fn a_second_change_behind_one_source_shows_in_the_records() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let newest = HashMap::from([after(a, Some("src_b"), "current")]);
        let moved = |id: Uuid, withdrawn, by: Option<&str>| MovedRecord {
            table: "observation".into(),
            id: id.to_string(),
            withdrawn,
            newest: by.map(String::from),
            newest_row: by.map(|_| newer(id).to_string()),
        };
        for (first, was) in [
            (fact(a, "superseded"), moved(a, false, Some("src_b"))),
            (fact(a, "retracted"), moved(a, true, None)),
        ] {
            let before = [first.clone(), fact(b, "current")];
            let after = [first, fact(b, "retracted")];
            assert_eq!(state_of("src_a", &before, &newest), state_of("src_a", &after, &newest));
            assert_eq!(moved_of(&before, &newest), std::slice::from_ref(&was));
            assert_eq!(moved_of(&after, &newest), [was, moved(b, true, None)]);
        }
        assert!(moved_of(&[fact(b, "current")], &newest).is_empty());
    }

    /// The source opens the version in use, so its state is "unchanged", and the records still name
    /// that version by its row.
    #[test]
    fn a_newer_version_with_the_same_source_shows_in_the_records_alone() {
        let id = Uuid::from_u128(1);
        let old = [fact(id, "superseded")];
        let (key, first) = after(id, Some("src_a"), "current");
        let second = Newest {
            id: Uuid::from_u128(201),
            ..first.clone()
        };
        for version in [first, second] {
            let row = version.id.to_string();
            let newest = HashMap::from([(key, version)]);
            assert_eq!(state_of("src_a", &old, &newest), SourceState::Unchanged, "{row}");
            let moved = moved_of(&old, &newest);
            assert_eq!(moved.len(), 1, "{row}");
            assert_eq!(moved[0].newest_row.as_deref(), Some(row.as_str()));
            assert_eq!((moved[0].newest.as_deref(), moved[0].withdrawn), (Some("src_a"), false));
        }
    }

    /// The source `src_page` confirms a record that has the source `src_a`. The newest version kept `src_a`.
    #[test]
    fn a_result_derived_again_is_unchanged_on_a_page_that_confirms_it() {
        let id = Uuid::from_u128(1);
        let version = |status: &str| Newest {
            root: id,
            id: newer(id),
            src_id: Some("src_a".into()),
            status: status.into(),
            kept: true,
        };
        let state = |table: &'static str, status| {
            let newest = HashMap::from([((table, id), version(status))]);
            state_of("src_page", &[fact_in(table, id, "superseded")], &newest)
        };
        assert_eq!(state("observation", "current"), SourceState::Unchanged);
        assert_eq!(state("observation", "retracted"), withdrawn(&["src_a"]));
        // a relative's source is that of one version, whatever source the next one has
        assert_eq!(state("family_member", "current"), corrected(&["src_a"]));

        // a result and a relative with the same id: each one has the state of its own row
        let relative = Newest {
            src_id: Some("src_b".into()),
            kept: false,
            ..version("current")
        };
        let newest = HashMap::from([
            (("observation", id), version("current")),
            (("family_member", id), relative),
        ]);
        let state = |table| state_of("src_page", &[fact_in(table, id, "superseded")], &newest);
        assert_eq!(state("observation"), SourceState::Unchanged);
        assert_eq!(state("family_member"), corrected(&["src_b"]));
    }

    #[test]
    fn an_edited_comment_is_no_change_of_its_value() {
        let (value, comment) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let newest = HashMap::from([
            (
                ("note", comment),
                Newest {
                    root: comment,
                    id: newer(comment),
                    src_id: Some("src_comment".into()),
                    status: "current".into(),
                    kept: false,
                },
            ),
            after(value, Some("src_value"), "current"),
        ]);
        for status in ["superseded", "retracted"] {
            let facts = [fact(value, "current"), fact_in("note", comment, status)];
            assert_eq!(state_of("src_a", &facts, &newest), SourceState::Unchanged, "{status}");
            assert!(moved_of(&facts, &newest).is_empty(), "{status}");
        }
        // controls: the value itself, and a source that only a note has
        let both = [fact(value, "superseded"), fact_in("note", comment, "superseded")];
        assert_eq!(state_of("src_a", &both, &newest), corrected(&["src_value"]));
        assert_eq!(state_of("src_a", &both[1..], &newest), corrected(&["src_comment"]));
    }
}
