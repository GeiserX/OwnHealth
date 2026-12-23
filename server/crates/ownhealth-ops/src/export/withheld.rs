//! What an archive leaves out for a caller who may not read every sensitive record (issue 538): the
//! records themselves, and every line that would tell that one was left out.
//!
//! A sensitive record needs `read:sensitive` and its category scope, by the rule of every other read
//! ([`ExportReach`] holds the answers). The rows the caller may not read are listed once, with the
//! earlier versions a sensitive one replaced and the sources only they cite. The writer then drops
//! every line that names one of those ids, as it does for the cycle history, and a line the caller may
//! read keeps its place with the link to a hidden row emptied: a hidden link reads as no link.

use std::collections::HashSet;

use futures::TryStreamExt;
use ownhealth_core::cycle_reach::ProfileIds;
use ownhealth_core::health_log::kinds::KINDS;
use ownhealth_core::notes::LEGACY_NOTE_KINDS;
use ownhealth_core::observations::{CATEGORIES, category_scope};
use ownhealth_core::review::MCP_CHANGE_KIND;
use ownhealth_core::{Result, documents, family, health_log};
use ownhealth_ingest_structured::fhir::mapping;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::{ExportReach, quote};

/// The clinical tables whose own labels say a row is sensitive, beside the health log kinds, the
/// relatives, the notes and the results, which have a rule of their own.
const RECORD_TABLES: [&str; 9] = [
    "allergy",
    "appointment",
    "care_directive",
    "condition",
    "encounter",
    "immunization",
    "medication_statement",
    "procedure",
    "supplement_plan",
];

const LABELLED: &str = "cardinality(t.sensitivity) > 0";

/// The columns that link one record to another. A hidden target reads as no link.
const LINKS: [&str; 4] = ["supersedes", "visit_id", "appointment_id", "course_id"];

/// The columns that name a document. A closed one reads as no link too.
const DOCUMENT_LINKS: [&str; 5] = [
    "document_id",
    "report_document_id",
    "supersedes_document",
    "derived_from",
    "near_duplicate_of",
];

/// Tables that repeat a source another record owns, so they never keep one in the archive.
const REPEATS_SOURCE: [&str; 4] = [
    "note_source",
    "family_ancestor_revision",
    "family_authored_change",
    "family_publication",
];

/// A hidden row: its id, its source, and the type and id of its resource as received.
type HiddenRow = (Uuid, Option<String>, Option<String>, Option<String>);

#[derive(Debug, Default)]
pub(super) struct Withheld {
    rows: HashSet<String>,
    documents: HashSet<Uuid>,
    /// `<type>/<id>` of the hidden rows' resources as received: a reference may name either id.
    references: HashSet<String>,
    /// The genome fact ids (`f_…`) of the hidden findings.
    facts: HashSet<String>,
    reach: Option<ExportReach>,
}

/// The rows `reach` may not read, as (table, condition over its alias `t`).
fn sensitive_rows(reach: ExportReach) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let quoted = |names: &[&str]| format!("'{}'", names.join("', '"));
    if !reach.sensitive_records {
        out.extend(RECORD_TABLES.iter().map(|table| (*table, LABELLED.to_string())));
        for spec in KINDS {
            let when = if spec.forced_labels.is_empty() {
                format!("cardinality({}) > 0", spec.sensitivity_sql("t"))
            } else {
                "true".into()
            };
            out.push((spec.table, when));
        }
        out.push((
            family::TABLE,
            "exists (select 1 from family_member_access a where a.id = t.id and a.sensitive)".into(),
        ));
    }
    for (reads, side) in [(reach.sensitive_records, "not in"), (reach.sensitive_summary, "in")] {
        if !reads {
            let kinds = quoted(&LEGACY_NOTE_KINDS);
            out.push(("note", format!("{LABELLED} and t.kind {side} ({kinds})")));
        }
    }
    let results: Vec<&str> = CATEGORIES
        .into_iter()
        .filter(|category| !reach.reads_sensitive(category_scope(category)))
        .collect();
    if !results.is_empty() {
        out.push((
            "observation",
            format!("{LABELLED} and t.category in ({})", quoted(&results)),
        ));
    }
    if let Some(hidden) = reach.hidden_genome() {
        out.push(("genome_finding", hidden.into()));
    }
    out
}

/// Whether a held payload, or anything inside it, is a sensitive fact `reach` may not read. `scope`
/// is the scope of what holds `v`. A result says its category, a proposed change its scope.
fn holds_sensitive(v: &Value, scope: &str, reach: ExportReach) -> bool {
    match v {
        Value::Array(items) => items.iter().any(|item| holds_sensitive(item, scope, reach)),
        Value::Object(held) => {
            let own = match held.get("category").and_then(Value::as_str) {
                Some(category) if category.starts_with("read:") => category,
                Some(category) if CATEGORIES.contains(&category) => category_scope(category),
                _ => scope,
            };
            let labelled = |labels: &Value| labels.as_array().is_some_and(|labels| !labels.is_empty());
            let held_sensitive =
                held.get("sensitivity").is_some_and(labelled) || held.get("restricted") == Some(&Value::Bool(true));
            if (held_sensitive || held.get("sensitive") == Some(&Value::Bool(true))) && !reach.reads_sensitive(own) {
                return true;
            }
            held.iter().any(|(key, inner)| match key.as_str() {
                "observation" => holds_sensitive(inner, "read:labs", reach),
                "resource" if inner["resourceType"] == "Observation" => {
                    mapping::is_sensitive(inner)
                        && !reach.reads_sensitive(category_scope(mapping::observation_category(inner)))
                }
                "resource" if inner.is_object() => mapping::is_sensitive(inner) && !reach.sensitive_records,
                _ => holds_sensitive(inner, own, reach),
            })
        }
        _ => false,
    }
}

/// Whether a health log kind whose records are always sensitive has this name.
fn always_sensitive(kind: &str) -> bool {
    health_log::kind(kind).is_some_and(|spec| !spec.forced_labels.is_empty())
}

impl Withheld {
    /// List what `reach` may not read on `profile` and hide its ids in `hidden`, which the writer
    /// checks every line against.
    pub(super) async fn load(
        conn: &mut PgConnection,
        profile: Uuid,
        reach: ExportReach,
        hidden: &mut ProfileIds,
    ) -> Result<Withheld> {
        let mut out = Withheld::default();
        if reach.reads_all_sensitive() {
            return Ok(out);
        }
        out.reach = Some(reach);
        let mut sources: HashSet<String> = HashSet::new();
        for (table, when) in sensitive_rows(reach) {
            // the earlier versions of a sensitive record are the same record
            let rows: Vec<HiddenRow> = sqlx::query_as(AssertSqlSafe(format!(
                "with recursive hidden(id) as (
                         select t.id from {table} t where t.profile_id = $1 and ({when})
                         union
                         select t.supersedes from {table} t join hidden h on h.id = t.id
                         where t.supersedes is not null
                     )
                     select t.id, t.src_id, to_jsonb(t.*) #>> '{{fhir,resourceType}}', to_jsonb(t.*) #>> '{{fhir,id}}'
                     from {table} t join hidden h on h.id = t.id where t.profile_id = $1",
                table = quote(table)
            )))
            .bind(profile)
            .fetch_all(&mut *conn)
            .await?;
            for (id, src, resource, received) in rows {
                out.rows.insert(id.to_string());
                sources.extend(src);
                if let (Some(resource), Some(received)) = (resource, received) {
                    out.references.insert(format!("{resource}/{received}"));
                }
            }
        }
        if let Some(flagged) = reach.hidden_genome() {
            let events: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select id from genome_event where profile_id = $1 and {flagged}"
            )))
            .bind(profile)
            .fetch_all(&mut *conn)
            .await?;
            out.rows.extend(events.iter().map(Uuid::to_string));
            let facts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select fact_id from genome_finding where profile_id = $1 and {flagged}
                 union select fact_id from genome_event where profile_id = $1 and {flagged} and fact_id is not null"
            )))
            .bind(profile)
            .fetch_all(&mut *conn)
            .await?;
            out.facts = facts.into_iter().collect();
        }
        // a family link says a relative exists
        let links: Vec<(Uuid, String)> = sqlx::query_as(
            "select id, src_id from family_edge where profile_id = $1
             and (from_member_id = any($2) or to_member_id = any($2))",
        )
        .bind(profile)
        .bind(out.row_ids())
        .fetch_all(&mut *conn)
        .await?;
        for (id, src) in links {
            out.rows.insert(id.to_string());
            sources.insert(src);
        }
        // the other sources of a hidden record, and those of a sensitive shared relative
        let more: Vec<String> = sqlx::query_scalar(
            "select src_id from observation_link where observation_id = any($1)
             union select src_id from archive_record_source where record_id = any($1)
             union select src_id from note_quote where note_id = any($1)
             union select src_id from family_ancestor_revision_access
                   where profile_id = $2 and sensitive and not $3",
        )
        .bind(out.row_ids())
        .bind(profile)
        .bind(reach.sensitive_records)
        .fetch_all(&mut *conn)
        .await?;
        sources.extend(more);
        out.hide_sources(&mut *conn, sources).await?;
        // a note about a hidden record goes with it, its earlier versions and its quotes too
        let notes: Vec<(Uuid, Option<String>)> = sqlx::query_as(
            "with recursive about(id) as (
                     select n.id from note n where n.profile_id = $1 and n.attach_to = any($2)
                     union
                     select n.supersedes from note n join about a on a.id = n.id where n.supersedes is not null
                 )
                 select n.id, n.src_id from note n join about a on a.id = n.id where n.profile_id = $1
                 union
                 select q.note_id, q.src_id from note_quote q join about a on a.id = q.note_id",
        )
        .bind(profile)
        .bind(out.rows.iter().cloned().collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?;
        let mut sources = HashSet::new();
        for (id, src) in notes {
            out.rows.insert(id.to_string());
            sources.extend(src);
        }
        out.hide_sources(&mut *conn, sources).await?;
        for id in &out.rows {
            hidden.hide(id.clone());
        }
        // the review items that hold a sensitive fact, or say which hidden row they were about
        let mut items: Vec<String> = Vec::new();
        {
            let mut rows = sqlx::query_scalar::<_, Value>(
                "select to_jsonb(r.*) - 'context_documents' - 'context_src_ids' from review_item r
                 where r.profile_id = $1",
            )
            .bind(profile)
            .fetch(&mut *conn);
            while let Some(item) = rows.try_next().await? {
                let payload = &item["payload"];
                let kind = payload["record_kind"]
                    .as_str()
                    .or_else(|| payload.pointer("/draft/record_kind").and_then(Value::as_str));
                if (!reach.sensitive_records && kind.is_some_and(always_sensitive))
                    || hidden.names(&item)
                    || holds_sensitive(payload, "read:records", reach)
                {
                    items.extend(item["id"].as_str().map(str::to_string));
                }
            }
        }
        for id in items {
            hidden.hide(id);
        }
        out.documents = Self::closed_documents(&mut *conn, profile, reach).await?;
        Ok(out)
    }

    fn row_ids(&self) -> Vec<Uuid> {
        self.rows.iter().filter_map(|id| id.parse().ok()).collect()
    }

    /// Hide each of `sources` that no row the caller may read cites as its own.
    async fn hide_sources(&mut self, conn: &mut PgConnection, mut sources: HashSet<String>) -> Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        let tables: Vec<String> = sqlx::query_scalar(
            "select c.table_name::text from information_schema.columns c
             join information_schema.tables t on t.table_schema = c.table_schema and t.table_name = c.table_name
             where c.table_schema = current_schema() and c.column_name = 'src_id' and t.table_type = 'BASE TABLE'
             and c.table_name::text <> all($1) order by c.table_name",
        )
        .bind(&REPEATS_SOURCE[..])
        .fetch_all(&mut *conn)
        .await?;
        let rows = self.row_ids();
        for table in tables {
            // the record a linking row belongs to
            let owner = match table.as_str() {
                "archive_record_source" => "record_id",
                "note_quote" => "note_id",
                "observation_link" => "observation_id",
                _ => "id",
            };
            let cited: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select distinct t.src_id from {} t where t.src_id = any($1) and t.{owner} <> all($2)",
                quote(&table)
            )))
            .bind(sources.iter().cloned().collect::<Vec<_>>())
            .bind(&rows)
            .fetch_all(&mut *conn)
            .await?;
            for src in cited {
                sources.remove(&src);
            }
        }
        self.rows.extend(sources);
        Ok(())
    }

    /// The documents whose file the caller may not open because of what it holds.
    async fn closed_documents(conn: &mut PgConnection, profile: Uuid, reach: ExportReach) -> Result<HashSet<Uuid>> {
        let rows: Vec<(Uuid, String, bool, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
            "select d.id, {}, {}, coalesce(d.flags ? 'archive_private', false),
             exists (select 1 from observation o left join src s on s.id = o.src_id
                     where (o.document_id = d.id or s.document_id = d.id) and cardinality(o.sensitivity) > 0)
             or exists (select 1 from review_item r
                        where r.document_id = d.id and oh_held_is_sensitive(r.payload->'observation'))
             or coalesce(d.flags ? 'unprojected', false)
             or (coalesce(d.flags ? 'sensitive', false) and not exists (
                 select 1 from src s where s.document_id = d.id and (
                     exists (select 1 from cycle_entry e where e.src_id = s.id)
                     or exists (select 1 from cycle_interval i where i.src_id = s.id)
                     or exists (select 1 from cycle_source_link l where l.src_id = s.id))))
             from document d where d.profile_id = $1",
            documents::scope_sql(),
            documents::sensitive_document_sql("d.id")
        )))
        .bind(profile)
        .fetch_all(conn)
        .await?;
        Ok(rows
            .into_iter()
            .filter(|(_, scope, sensitive, private, beyond_records)| {
                let closed = match scope.as_str() {
                    // a genome file is sensitive whatever was read from it
                    "read:genome" => !reach.sensitive_genome,
                    // A device file goes to every manager of the profile (`opens`). One that is sensitive
                    // only through the records it holds follows their scope. A sensitive result in it,
                    // or a part nobody read, needs the scope of the file. The cycle import marks its own file
                    // as sensitive, so there the mark says no more than its records do.
                    "read:wearables" => {
                        *sensitive && !reach.wearables.1 && (*beyond_records || !reach.sensitive_records)
                    }
                    scope => *sensitive && !reach.reads_sensitive(scope),
                };
                closed || (*private && !reach.sensitive_records)
            })
            .map(|(id, ..)| id)
            .collect())
    }

    pub(super) fn row(&self, id: &str) -> bool {
        self.rows.contains(id)
    }

    pub(super) fn document(&self, id: Uuid) -> bool {
        self.documents.contains(&id)
    }

    fn closed(&self, id: &Value) -> bool {
        id.as_str()
            .and_then(|id| id.parse().ok())
            .is_some_and(|id| self.document(id))
    }

    /// Whether the archive does not even name `table`: every row of it is sensitive.
    pub(super) fn table(&self, table: &str) -> bool {
        self.reach.is_some_and(|reach| !reach.sensitive_records)
            && health_log::kind_for_table(table).is_some_and(|spec| !spec.forced_labels.is_empty())
    }

    /// Take the references to a hidden record out of a resource the caller may read. True when `v`
    /// itself is one, or holds nothing else.
    pub(super) fn unreference(&self, v: &mut Value) -> bool {
        if self.reach.is_none() {
            return false;
        }
        match v {
            Value::Array(items) => {
                let before = items.len();
                items.retain_mut(|item| !self.unreference(item));
                before > 0 && items.is_empty()
            }
            Value::Object(fields) => {
                if fields
                    .get("reference")
                    .and_then(Value::as_str)
                    .is_some_and(|r| self.refers(r))
                {
                    return true;
                }
                let before = fields.len();
                fields.retain(|_, field| !self.unreference(field));
                before > 0 && fields.is_empty()
            }
            _ => false,
        }
    }

    /// `Condition/7`, `https://server/fhir/Condition/7` or either with `/_history/2`.
    fn refers(&self, reference: &str) -> bool {
        let reference = reference.split("/_history/").next().unwrap_or(reference);
        let mut parts = reference.rsplit(['/', ':']);
        let id = parts.next().unwrap_or_default();
        let resource = parts.next().unwrap_or_default();
        self.rows.contains(id) || self.references.contains(&format!("{resource}/{id}"))
    }

    /// A stored row as the caller may have it, or None when it traces a hidden record.
    pub(super) fn raw_row(&self, table: &str, mut row: Value) -> Option<Value> {
        let Some(reach) = self.reach else {
            return Some(row);
        };
        match table {
            "audit_event" if self.audit_traces(&row, reach) => return None,
            "genome_finding_withdrawal" if row["fact_id"].as_str().is_some_and(|id| self.facts.contains(id)) => {
                return None;
            }
            // how many facts the rules left out as sensitive
            "state_snapshot" if !reach.counts_sensitive() => {
                if let Some(withheld) = row.pointer_mut("/body/withheld").filter(|w| w.is_object()) {
                    *withheld = match withheld["minor_rule"].as_i64() {
                        Some(minor) if minor != 0 => json!({"sensitive": 0, "minor_rule": minor}),
                        _ => Value::Null,
                    };
                }
            }
            // how many sensitive facts an earlier read left out
            "audit_event" if !reach.counts_sensitive() => {
                if let Some(withheld) = row.get_mut("withheld").and_then(Value::as_object_mut) {
                    if withheld.contains_key("sensitive") {
                        withheld.insert("sensitive".into(), json!(0));
                    }
                    if let Some(Value::Array(scopes)) = withheld.get_mut("by_scope") {
                        scopes.retain(|scope| scope != "sensitive");
                    }
                }
            }
            // An agent's proposal shows in the app whatever its session read, so it stays without the
            // closed files. A proposed change does not (`review_shown`), and the writer leaves it out.
            "review_item" if row["kind"] != MCP_CHANGE_KIND => {
                if let Some(read) = row.get_mut("context_documents")
                    && let Some(ids) = read.as_array_mut()
                {
                    ids.retain(|id| !self.closed(id));
                    if ids.is_empty() {
                        *read = Value::Null;
                    }
                }
            }
            "state_snapshot" | "audit_event" | "review_item" | "src" => {}
            _ => {
                if let Some(fields) = row.as_object_mut() {
                    self.clear_links(fields);
                }
            }
        }
        Some(row)
    }

    fn audit_traces(&self, row: &Value, reach: ExportReach) -> bool {
        let kind = row["resource_type"].as_str().is_some_and(always_sensitive)
            || row["args_summary"].as_str().is_some_and(|args| {
                args.split([' ', ';'])
                    .filter_map(|arg| arg.strip_prefix("record_kind="))
                    .any(always_sensitive)
            });
        let fact = !self.facts.is_empty()
            && row["resource_ids"]
                .as_array()
                .is_some_and(|ids| ids.iter().filter_map(Value::as_str).any(|id| self.facts.contains(id)));
        (kind && !reach.sensitive_records) || fact
    }

    fn clear_links(&self, fields: &mut Map<String, Value>) {
        let hidden = |v: &Value| v.as_str().is_some_and(|id| self.rows.contains(id));
        for key in LINKS {
            if let Some(link) = fields.get_mut(key).filter(|v| hidden(v)) {
                *link = Value::Null;
            }
        }
        for key in DOCUMENT_LINKS {
            if let Some(document) = fields.get_mut(key).filter(|v| self.closed(v)) {
                *document = Value::Null;
            }
        }
        if let Some(Value::Array(relatives)) = fields.get_mut("relative_ids") {
            relatives.retain(|id| !hidden(id));
        }
        // a prevention decision names its evidence by table and id
        if fields.get("evidence_id").is_some_and(hidden) {
            fields.insert("evidence_table".into(), Value::Null);
            fields.insert("evidence_id".into(), Value::Null);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_RECORDS: ExportReach = ExportReach {
        sensitive_records: false,
        ..ExportReach::FULL
    };

    #[test]
    fn a_held_fact_is_judged_by_its_own_scope() {
        let lab = json!({"observation": {"category": "laboratory", "sensitivity": ["reproductive"]}});
        assert!(!holds_sensitive(&lab, "read:records", NO_RECORDS));
        let no_labs = ExportReach {
            sensitive_labs: false,
            ..ExportReach::FULL
        };
        assert!(holds_sensitive(&lab, "read:records", no_labs));
        let unnamed = json!({"rows": [{"observation": {"sensitivity": ["reproductive"]}}]});
        assert!(holds_sensitive(&unnamed, "read:records", no_labs));
        for payload in [
            json!({"record": {"sensitivity": ["mental_health"]}}),
            json!({"member": {"sensitivity": [], "restricted": true}}),
            json!({"category": "read:records", "sensitive": true, "draft": {}}),
            json!({"resource": {"resourceType": "Condition", "meta": {"security": [{"code": "PSY"}]}}}),
        ] {
            assert!(holds_sensitive(&payload, "read:records", NO_RECORDS), "{payload}");
            assert!(
                !holds_sensitive(&payload, "read:records", ExportReach::FULL),
                "{payload}"
            );
        }
        for payload in [
            json!({"record": {"sensitivity": []}}),
            json!({"category": "read:records", "sensitive": false}),
            json!({"counts": {"sensitive": 0}}),
        ] {
            assert!(!holds_sensitive(&payload, "read:records", NO_RECORDS), "{payload}");
        }
    }

    #[test]
    fn a_reference_to_a_hidden_record_leaves_its_resource() {
        let withheld = Withheld {
            references: HashSet::from(["Condition/c-7".to_string()]),
            reach: Some(NO_RECORDS),
            ..Withheld::default()
        };
        let mut visit = json!({
            "resourceType": "Encounter",
            "diagnosis": [{"condition": {"reference": "https://fhir.example/r4/Condition/c-7/_history/2"}}],
            "reasonReference": [{"reference": "Condition/c-7"}, {"reference": "Condition/c-8"}],
            "location": [],
        });
        assert!(!withheld.unreference(&mut visit));
        assert_eq!(
            visit,
            json!({"resourceType": "Encounter", "reasonReference": [{"reference": "Condition/c-8"}], "location": []})
        );
    }
}
