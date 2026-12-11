//! What a caller sees of the cycle history outside its own routes: the one rule for every row that
//! can name it (an audit row, a review item and the ids its agent read, an archive row).
//!
//! The cycle history has ids: a daily entry's, a period's and a source link's own id, the src id
//! behind each, the document id and src ids of a cycle CSV original, the review item id of a proposed
//! cycle change and the src id its approval wrote. [`ID_SOURCES`] says where each lives; it is the only
//! definition, and the SQL probe, the SQL listing and the Rust checks are all rendered from it. A
//! caller sees these ids on a profile where its grant reads the cycle history
//! ([`crate::access::CYCLE_DATA`]); anywhere else a row that names one is a trace of data the caller
//! must not learn exists, its count included.
//!
//! A value names an id when one of its tokens is that id. Tokens are the runs of `[A-Za-z0-9_-]`, so
//! a URI (`ownhealth://source/src_…`), an argument summary (`id=…`) or a JSON document names the ids
//! inside it, in SQL ([`TOKEN_SPLIT`]) and in Rust ([`tokens`]) alike.
//!
//! The readers:
//! - the audit log: [`audit_rows_sql`] is the only query text that reads `audit_event` for display;
//!   REST `/api/audit`, `/api/audit/who`, `/api/mcp/session-report`, the MCP access log and the
//!   archive read through it (`ownhealth-api/tests/cycle_reach.rs` fails on any other reader);
//! - review items: [`review_item`] decides whether an item shows and which of the ids its agent read
//!   it shows (`ReviewItem` never serializes those ids itself);
//! - the archive: [`ProfileIds`] drops every row that names a hidden id.

use std::collections::HashSet;

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Result;
use crate::access::{CYCLE_DATA, Permission};
use crate::review::ReviewItem;

/// One place a cycle-history id lives: `column` of `table` (aliased `x`), on rows where `when` holds.
struct IdSource {
    table: &'static str,
    column: &'static str,
    uuid: bool,
    when: &'static str,
}

/// A proposed change to the cycle history (a review item, aliased `x`).
const CYCLE_PROPOSAL: &str = "x.payload #>> '{draft,record_kind}' like 'cycle\\_%'";
const UUID_RE: &str = "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$";

/// Every place a cycle-history id lives. Add a row here when the cycle history gains a table or a
/// kind of source; nothing else needs to change.
const ID_SOURCES: [IdSource; 10] = [
    IdSource {
        table: "cycle_entry",
        column: "id",
        uuid: true,
        when: "true",
    },
    IdSource {
        table: "cycle_entry",
        column: "src_id",
        uuid: false,
        when: "true",
    },
    IdSource {
        table: "cycle_interval",
        column: "id",
        uuid: true,
        when: "true",
    },
    IdSource {
        table: "cycle_interval",
        column: "src_id",
        uuid: false,
        when: "true",
    },
    IdSource {
        table: "cycle_source_link",
        column: "id",
        uuid: true,
        when: "true",
    },
    IdSource {
        table: "cycle_source_link",
        column: "src_id",
        uuid: false,
        when: "true",
    },
    // the original of a cycle CSV import, and the sources that cite it
    IdSource {
        table: "document",
        column: "id",
        uuid: true,
        when: "x.doc_type = 'cycle'",
    },
    IdSource {
        table: "src",
        column: "id",
        uuid: false,
        when: "exists (select 1 from document d where d.id = x.document_id and d.doc_type = 'cycle')",
    },
    // a proposed cycle change, and the source its approval wrote (`import_ref` = proposal#<item id>)
    IdSource {
        table: "review_item",
        column: "id",
        uuid: true,
        when: CYCLE_PROPOSAL,
    },
    IdSource {
        table: "src",
        column: "id",
        uuid: false,
        when: "exists (select 1 from review_item r where r.id = (case when x.import_ref ~ \
               '^proposal#[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' \
               then substr(x.import_ref, 10)::uuid end) and r.payload #>> '{draft,record_kind}' like 'cycle\\_%')",
    },
];

/// The SQL pattern that splits a text into the tokens [`tokens`] gives.
pub const TOKEN_SPLIT: &str = "[^A-Za-z0-9_-]+";

/// The tokens of `text` an id can be: runs of `[A-Za-z0-9_-]`.
pub fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .filter(|t| !t.is_empty())
}

/// SQL boolean: the token `t` (a text expression) is an id of the cycle history. Each test is an
/// index lookup; the `case` keeps a token that is no UUID away from the UUID columns.
fn names_cycle_sql(t: &str) -> String {
    let probe = |uuid: bool| {
        ID_SOURCES
            .iter()
            .filter(|s| s.uuid == uuid)
            .map(|s| {
                let value = if uuid { format!("{t}::uuid") } else { t.to_string() };
                format!(
                    "exists (select 1 from {table} x where x.{column} = {value} and ({when}))",
                    table = s.table,
                    column = s.column,
                    when = s.when
                )
            })
            .collect::<Vec<_>>()
            .join(" or ")
    };
    format!(
        "(case when {t} ~ '{UUID_RE}' then ({uuid}) else ({text}) end)",
        uuid = probe(true),
        text = probe(false)
    )
}

/// SQL boolean: some token of the text array `arr` is an id of the cycle history.
fn array_names_cycle_sql(arr: &str) -> String {
    format!(
        "exists (select 1 from unnest({arr}) as ids(v), regexp_split_to_table(ids.v, '{TOKEN_SPLIT}') as k(t) \
         where {})",
        names_cycle_sql("k.t")
    )
}

/// The tools whose every call reads or writes the cycle history: the REST cycle routes and the
/// daily log's own routes (`private_records`, resource type `cycle_entry`), and the MCP cycle tools.
pub const CYCLE_AUDIT_TOOLS: [&str; 3] = ["cycle", "list_cycle_entries", "get_cycle_history"];

/// SQL boolean: the audit row `e` (a table alias) is a trace of the cycle history. It reads what the
/// writer stored: a `cycle_*` resource type, a cycle tool, a `record_kind=cycle_*` argument, or an id
/// of the cycle history anywhere in its resource ids, src ids or arguments. So it holds for rows
/// written before it, by any writer, and the append-only log is never updated. A row with none of
/// these set is no trace: the test is never NULL.
fn audit_trace_sql(e: &str) -> String {
    let tools = CYCLE_AUDIT_TOOLS.join("', '");
    format!(
        "coalesce(({e}.resource_type like 'cycle\\_%' or {e}.tool in ('{tools}') \
         or {e}.args_summary ~ '(^| )record_kind=cycle_' \
         or {ids}), false)",
        ids = array_names_cycle_sql(&format!(
            "array_cat(array_cat({e}.resource_ids, {e}.src_ids), array[{e}.args_summary])"
        ))
    )
}

/// The audit rows a reader may see, as a FROM item named `alias`: every row that is no trace of the
/// cycle history, and the traces on the profiles in `readers` (a SQL uuid array expression, bound
/// from [`readers`]). The only way the server reads `audit_event` to show it.
pub fn audit_rows_sql(alias: &str, readers: &str) -> String {
    format!(
        "(select * from audit_event shown where shown.profile_id = any({readers}) or not {}) {alias}",
        audit_trace_sql("shown")
    )
}

/// The profiles among `perms` where the caller's own grant reads the cycle history: the ones whose
/// cycle traces the caller may see.
pub fn readers(perms: &[Permission]) -> Vec<Uuid> {
    perms
        .iter()
        .filter(|p| p.own_has(CYCLE_DATA))
        .map(|p| p.profile.id)
        .collect()
}

/// The ids of the cycle history among `candidates`.
async fn cycle_ids_among(conn: &mut PgConnection, candidates: Vec<String>) -> Result<HashSet<String>> {
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select c.t from unnest($1::text[]) as c(t) where {}",
        names_cycle_sql("c.t")
    )))
    .bind(candidates)
    .fetch_all(conn)
    .await?;
    Ok(found.into_iter().collect())
}

/// Every token of every string in `v`, keys included.
fn value_tokens<'v>(v: &'v Value, out: &mut HashSet<&'v str>) {
    match v {
        Value::String(s) => out.extend(tokens(s)),
        Value::Array(items) => items.iter().for_each(|i| value_tokens(i, out)),
        Value::Object(m) => {
            for (k, v) in m {
                out.extend(tokens(k));
                value_tokens(v, out);
            }
        }
        _ => {}
    }
}

/// What a reader is shown of the ids an agent read before it filed a review item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShownContext {
    pub documents: Option<Vec<Uuid>>,
    pub src_ids: Option<Vec<String>>,
}

/// Whether a review item shows to a reader, and what it shows of the ids its agent read. `reads` is
/// whether the reader reads the cycle history on the item's profile ([`reads`]). An item that names
/// an id of the cycle history anywhere but in those ids (it is a cycle proposal, it cites a cycle
/// source or the cycle CSV original) does not show: None, as for an item that does not exist. The ids
/// its agent read are facts about the agent, so the item shows without the ones of the cycle history.
pub async fn review_item(conn: &mut PgConnection, reads: bool, item: &ReviewItem) -> Result<Option<ShownContext>> {
    let mut shown = ShownContext {
        documents: item.context_documents.clone(),
        src_ids: item.context_src_ids.clone(),
    };
    if reads {
        return Ok(Some(shown));
    }
    // `ReviewItem` never serializes the context ids, so this is every other field
    let body = serde_json::to_value(item)?;
    let mut body_tokens: HashSet<&str> = HashSet::new();
    value_tokens(&body, &mut body_tokens);
    let mut all: Vec<String> = body_tokens.iter().map(|t| (*t).to_string()).collect();
    all.extend(shown.documents.iter().flatten().map(Uuid::to_string));
    all.extend(shown.src_ids.iter().flatten().cloned());
    all.sort();
    all.dedup();
    let cycle = cycle_ids_among(conn, all).await?;
    if cycle.is_empty() {
        return Ok(Some(shown));
    }
    if body_tokens.iter().any(|t| cycle.contains(*t)) {
        return Ok(None);
    }
    shown.documents = shown
        .documents
        .map(|docs| {
            docs.into_iter()
                .filter(|d| !cycle.contains(&d.to_string()))
                .collect::<Vec<_>>()
        })
        .filter(|d| !d.is_empty());
    shown.src_ids = shown
        .src_ids
        .map(|ids| ids.into_iter().filter(|s| !cycle.contains(s)).collect::<Vec<_>>())
        .filter(|s| !s.is_empty());
    Ok(Some(shown))
}

/// Whether `perm` reads the cycle history: the rule [`review_item`] takes, as the documents take it.
pub fn reads(perm: &Permission) -> bool {
    perm.has(CYCLE_DATA)
}

/// The ids of one profile's cycle history, for a reader that walks the profile's rows itself (the
/// archive). Empty for a reader who reads the history.
#[derive(Debug, Clone, Default)]
pub struct ProfileIds {
    ids: HashSet<String>,
}

impl ProfileIds {
    /// The ids hidden from a reader of `profile_id`: all of the profile's cycle-history ids, or none
    /// when `reads`.
    pub async fn hidden(conn: &mut PgConnection, profile_id: Uuid, reads: bool) -> Result<ProfileIds> {
        if reads {
            return Ok(ProfileIds::default());
        }
        let listing = ID_SOURCES
            .iter()
            .map(|s| {
                format!(
                    "select x.{column}::text from {table} x where x.profile_id = $1 and ({when})",
                    table = s.table,
                    column = s.column,
                    when = s.when
                )
            })
            .collect::<Vec<_>>()
            .join(" union ");
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(listing))
            .bind(profile_id)
            .fetch_all(conn)
            .await?;
        Ok(ProfileIds {
            ids: ids.into_iter().collect(),
        })
    }

    /// Whether `id` is hidden.
    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Whether any string of `v` (keys included) names a hidden id.
    pub fn names(&self, v: &Value) -> bool {
        if self.ids.is_empty() {
            return false;
        }
        let mut found = HashSet::new();
        value_tokens(v, &mut found);
        found.iter().any(|t| self.ids.contains(*t))
    }

    /// An archive row of `review_item` as the reader may have it: the ids its agent read without the
    /// hidden ones, or None when the item itself names one ([`review_item`]'s rule).
    pub fn review_row(&self, mut row: Value) -> Option<Value> {
        if self.ids.is_empty() {
            return Some(row);
        }
        let obj = row.as_object_mut()?;
        let mut context = Vec::new();
        for key in ["context_documents", "context_src_ids"] {
            if let Some(v) = obj.shift_remove(key) {
                context.push((key, v));
            }
        }
        if self.names(&row) {
            return None;
        }
        let obj = row.as_object_mut()?;
        for (key, v) in context {
            let kept = match v {
                Value::Array(items) => {
                    let kept: Vec<Value> = items
                        .into_iter()
                        .filter(|i| i.as_str().is_none_or(|s| !self.ids.contains(s)))
                        .collect();
                    if kept.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(kept)
                    }
                }
                other => other,
            };
            obj.insert(key.into(), kept);
        }
        Some(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_sources_name_the_cycle_document_type() {
        assert_eq!(crate::documents::CYCLE_DOC_TYPE, "cycle");
        assert_eq!(
            ID_SOURCES
                .iter()
                .filter(|s| s.when.contains("doc_type = 'cycle'"))
                .count(),
            2
        );
    }

    #[test]
    fn tokens_split_uris_and_arguments() {
        let t: Vec<_> = tokens("ownhealth://source/src_ab12cd34 id=1f0e;x").collect();
        assert_eq!(t, ["ownhealth", "source", "src_ab12cd34", "id", "1f0e", "x"]);
    }

    #[test]
    fn a_review_row_drops_when_its_body_names_a_hidden_id_and_strips_its_context() {
        let hidden = ProfileIds {
            ids: ["src_cyc00001".to_string()].into_iter().collect(),
        };
        let row = serde_json::json!({"payload": {"based_on": ["src_cyc00001"]}, "context_src_ids": null});
        assert_eq!(hidden.review_row(row), None);
        let row = serde_json::json!({"payload": {}, "context_src_ids": ["src_cyc00001", "src_plain001"]});
        assert_eq!(
            hidden.review_row(row),
            Some(serde_json::json!({"payload": {}, "context_src_ids": ["src_plain001"]}))
        );
        let row = serde_json::json!({"payload": {}, "context_src_ids": ["src_cyc00001"]});
        assert_eq!(
            hidden.review_row(row),
            Some(serde_json::json!({"payload": {}, "context_src_ids": null}))
        );
    }
}
