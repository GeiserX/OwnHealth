//! What an archive leaves out for a caller who may not read every sensitive record (issue 538): the
//! records themselves, and every line that would tell that one was left out.
//!
//! A sensitive record needs `read:sensitive` and its category scope, by the rule of every other read
//! ([`ExportReach`] holds the answers). The rows the caller may not read are listed once, with the
//! earlier versions a sensitive one replaced and the sources only they cite. The writer then drops
//! every line that names one of those ids, as it does for the cycle history, and a line the caller may
//! read keeps its place with the link to a hidden row emptied: a hidden link reads as no link.

use std::collections::HashSet;
use std::ops::Range;

use futures::TryStreamExt;
use ownhealth_core::cycle_reach::{ProfileIds, tokens};
use ownhealth_core::health_log::kinds::KINDS;
use ownhealth_core::notes::LEGACY_NOTE_KINDS;
use ownhealth_core::observations::{CATEGORIES, category_scope};
use ownhealth_core::review::MCP_CHANGE_KIND;
use ownhealth_core::{Result, documents, family, health_log};
use ownhealth_genome::clinvar::other_reader_sql;
use ownhealth_genome::withdrawal;
use ownhealth_ingest_structured::fhir::mapping;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::review_items::Items;
use super::{ExportReach, proposal_evidence, quote};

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
    /// The digests of uploads that the log may show.
    digests: documents::UploadDigests,
    /// The digests of the closed files, and how each starts: a source may name its import by them.
    closed_digests: HashSet<String>,
    /// The person's files that the caller may open, their digests, and how each starts.
    open_documents: HashSet<Uuid>,
    open_digests: HashSet<String>,
    /// `<type>/<id>` of the hidden rows' resources as received: a reference may name either id.
    references: HashSet<String>,
    /// The genome fact ids (`f_…`) of the hidden findings.
    facts: HashSet<String>,
    /// Those of `facts` whose withdrawal stays out: no other copy of the finding speaks for it to this reader.
    withdrawals: HashSet<String>,
    /// The row ids of the hidden findings and ClinVar changes, and the sources that only findings cite.
    genome: HashSet<String>,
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

/// A stored log entry or daily state of a minor without what tells of a result the minor rule hides (#561). Every
/// minor's row reads the same, with a hidden result or without one. An older version stored the numbers and the
/// ids. The hash of a daily state covers its number, so it stays out too. The log follows the rule of the app.
pub(super) fn shown_for_a_minor(table: &str, mut row: Value) -> Value {
    match table {
        "audit_event" => {
            let about = row["resource_type"].as_str().map(str::to_string);
            ownhealth_core::audit::show_for_a_minor(&mut row, about.as_deref());
        }
        "state_snapshot" => {
            row["state_hash"] = Value::Null;
            if let Some(body) = row["body"].as_object_mut() {
                body.insert("state_hash".into(), Value::Null);
                body.insert("withheld".into(), json!({"sensitive": 0, "minor_rule": 1}));
            }
        }
        _ => {}
    }
    row
}

/// A dataset row for a caller who may not open the genome files: without their digests and sizes (#599).
fn without_digests(row: &mut Value) {
    if let Some(columns) = row.as_object_mut() {
        columns.retain(|name, _| !name.ends_with("_sha256") && !name.ends_with("_blob"));
    }
    for list in ["files", "inputs"] {
        for file in row.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(file) = file.as_object_mut() {
                file.shift_remove("bytes");
            }
        }
    }
}

/// Whether a health log kind whose records are always sensitive has this name.
fn always_sensitive(kind: &str) -> bool {
    health_log::kind(kind).is_some_and(|spec| !spec.forced_labels.is_empty())
}

/// A log entry without the document and the job of an accepted upload ([`documents::import_transfer`], #635).
fn without_landed(entry: &mut Value) {
    let [action, about] = ["action", "resource_type"].map(|key| entry[key].as_str().map(str::to_string));
    if let Some(ids) = entry.get_mut("resource_ids").and_then(Value::as_array_mut) {
        documents::import_transfer::without_landed_ids(action.as_deref(), about.as_deref(), ids);
    }
}

impl Withheld {
    /// List what `reach` may not read on `profile` and hide its ids in `hidden`, which the writer
    /// checks every line against.
    pub(super) async fn load(
        conn: &mut PgConnection,
        profile: Uuid,
        reach: ExportReach,
        shown: &Items,
        hidden: &mut ProfileIds,
    ) -> Result<Withheld> {
        let mut out = Withheld::default();
        // The rule of the file route. `reach.genome_files` also says yes when the person has no genome data yet,
        // and an import can still wait or have failed.
        let opens_genome = reach.genome_switch && reach.genome_files_granted && !reach.minor;
        let files: Vec<(Uuid, String)> =
            sqlx::query_as("select id, encode(blob_sha256, 'hex') from document where profile_id = $1")
                .bind(profile)
                .fetch_all(&mut *conn)
                .await?;
        // Only who manages the profile makes an archive. The log shows the digest of a device archive by the rule of
        // the app, which asks for the wearables too.
        let archives = if reach.wearables.0 {
            documents::archive_digests(&mut *conn, profile).await?
        } else {
            Vec::new()
        };
        if reach.reads_all_sensitive() && reach.genome_files {
            // only the originals of the cycle history can be closed here, and a genome import that brought no data
            out.load_digests(&mut *conn, profile, files, archives, opens_genome, hidden)
                .await?;
            return Ok(out);
        }
        out.reach = Some(reach);
        let mut sources: HashSet<String> = HashSet::new();
        let mut genome_sources: HashSet<String> = HashSet::new();
        for (table, when) in sensitive_rows(reach) {
            let genome = table == "genome_finding";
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
                if genome {
                    out.genome.insert(id.to_string());
                    genome_sources.extend(src);
                } else {
                    sources.extend(src);
                }
                if let (Some(resource), Some(received)) = (resource, received) {
                    out.references.insert(format!("{resource}/{received}"));
                }
            }
        }
        if let Some(flagged) = reach.hidden_genome() {
            let mut ask = withdrawal::without_jit(&mut *conn).await?;
            let events: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select id from genome_event where profile_id = $1 and ({flagged} or ({} and {}))",
                reach.minor,
                other_reader_sql("genome_event", true)
            )))
            .bind(profile)
            .fetch_all(&mut *ask)
            .await?;
            withdrawal::jit_as_before(ask).await?;
            out.rows.extend(events.iter().map(Uuid::to_string));
            out.genome.extend(events.iter().map(Uuid::to_string));
            let facts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "select fact_id from genome_finding where profile_id = $1 and {flagged}
                 union select fact_id from genome_event where profile_id = $1 and {flagged} and fact_id is not null"
            )))
            .bind(profile)
            .fetch_all(&mut *conn)
            .await?;
            out.facts = facts.into_iter().collect();
            // a finding can be in two files and be kept back in one only (#598)
            let shown =
                withdrawal::shown_facts(&mut *conn, profile, reach.minor, |row| reach.hides_finding(row)).await?;
            out.withdrawals = out.facts.difference(&shown).cloned().collect();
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
        out.genome.extend(genome_sources.difference(&sources).cloned());
        sources.extend(genome_sources);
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
        // a decision about a claim gap names the day of a claim, whose file needs read:sensitive
        if !reach.sensitive_records {
            let decisions: Vec<Uuid> = sqlx::query_scalar(
                "select id from prevention_decision where profile_id = $1 and starts_with(item_key, $2)",
            )
            .bind(profile)
            .bind(ownhealth_rules::claims::DUE_PREFIX)
            .fetch_all(&mut *conn)
            .await?;
            out.rows.extend(decisions.iter().map(Uuid::to_string));
        }
        for id in &out.rows {
            hidden.hide(id.clone());
        }
        out.documents = Self::closed_documents(&mut *conn, profile, reach).await?;
        out.load_digests(&mut *conn, profile, files, archives, opens_genome, hidden)
            .await?;
        // the review items that hold a sensitive fact, are about a closed file, or say which hidden row they
        // were about, once the caller's form of them leaves out the checks that only quote one
        let mut items: Vec<String> = Vec::new();
        {
            let mut rows =
                sqlx::query_scalar::<_, Value>("select to_jsonb(r.*) from review_item r where r.profile_id = $1")
                    .bind(profile)
                    .fetch(&mut *conn);
            while let Some(stored) = rows.try_next().await? {
                let id = stored["id"].as_str().map(str::to_string);
                let Some(mut item) = shown.shown(stored) else {
                    items.extend(id);
                    continue;
                };
                if out.review_row(item.clone()).is_none() {
                    items.extend(id);
                    continue;
                }
                if let Some(columns) = item.as_object_mut() {
                    columns.shift_remove("context_documents");
                    columns.shift_remove("context_src_ids");
                }
                let payload = &item["payload"];
                let kind = payload["record_kind"]
                    .as_str()
                    .or_else(|| payload.pointer("/draft/record_kind").and_then(Value::as_str));
                if (!reach.sensitive_records && kind.is_some_and(always_sensitive))
                    || hidden.names(&item)
                    || holds_sensitive(payload, "read:records", reach)
                {
                    items.extend(id);
                }
            }
        }
        for id in items {
            hidden.hide(id);
        }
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

    /// Which digests the archive may show. `files` are the person's documents, and `archives` the device archives with
    /// the documents of their readings.
    async fn load_digests(
        &mut self,
        conn: &mut PgConnection,
        profile: Uuid,
        files: Vec<(Uuid, String)>,
        archives: Vec<(Uuid, String)>,
        opens_genome: bool,
        hidden: &ProfileIds,
    ) -> Result<()> {
        let mut digests = Vec::new();
        for (id, digest) in files {
            let opens = !self.documents.contains(&id) && !hidden.contains(&id.to_string());
            // a source names a manifest by the whole digest, and any other file by its start
            let names = documents::digest_starts(&digest)
                .chain([digest.as_str()])
                .map(str::to_string);
            if opens {
                self.open_documents.insert(id);
                self.open_digests.extend(names);
            } else {
                self.closed_digests.extend(names);
            }
            digests.push((digest, opens));
        }
        digests.extend(
            archives
                .into_iter()
                .map(|(id, digest)| (digest, self.open_documents.contains(&id))),
        );
        self.digests = documents::UploadDigests::load(conn, profile, digests, opens_genome).await?;
        Ok(())
    }

    /// The documents whose file the caller may not open because of what it holds.
    async fn closed_documents(conn: &mut PgConnection, profile: Uuid, reach: ExportReach) -> Result<HashSet<Uuid>> {
        let rows: Vec<(Uuid, String, bool, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
            "select d.id, {}, {}, coalesce(d.flags ? 'archive_private', false),
             exists (with recursive version(id, sensitive) as (
                         (select f.id, cardinality(f.sensitivity) > 0 from observation f where f.document_id = d.id
                          union all
                          select f.id, cardinality(f.sensitivity) > 0 from observation f
                              join src s on s.id = f.src_id where s.document_id = d.id)
                         union
                         select n.id, n.sensitive from version v cross join lateral (
                             select n.id, cardinality(n.sensitivity) > 0 as sensitive from observation n
                             where n.supersedes = v.id offset 0) n)
                     select 1 from version where sensitive)
             or exists (select 1 from observation_link l join observation o on o.id = l.observation_id
                        where l.document_id = d.id and cardinality(o.sensitivity) > 0)
             or exists (select 1 from src s join observation_link l on l.src_id = s.id
                        join observation o on o.id = l.observation_id
                        where s.document_id = d.id and cardinality(o.sensitivity) > 0)
             or exists (select 1 from review_item r
                        where r.document_id = d.id and oh_held_is_sensitive(r.payload->'observation'))
             or coalesce(d.flags ? 'unprojected', false)
             or (not $2 and exists (
                 with recursive version(id, hidden) as (
                         (select f.id, cardinality(f.sensitivity) > 0 and f.kind = any($3) from note f
                              join src s on s.id = f.src_id where s.document_id = d.id)
                         union
                         select n.id, n.hidden from version v cross join lateral (
                             select n.id, cardinality(n.sensitivity) > 0 and n.kind = any($3) as hidden from note n
                             where n.supersedes = v.id offset 0) n)
                     select 1 from version where hidden))
             or exists (select 1 from wearable_derivation w where w.document_id = d.id and w.sensitive)
             or (coalesce(d.flags ? 'sensitive', false) and not (
                 d.flags->'sensitive' = 'true'::jsonb
                 and exists (select 1 from src s where s.document_id = d.id and (
                     exists (select 1 from cycle_entry e where e.src_id = s.id)
                     or exists (select 1 from cycle_interval i where i.src_id = s.id)
                     or exists (select 1 from cycle_source_link l where l.src_id = s.id)))
                 and not exists (select 1 from src s where s.document_id = d.id and (
                     exists (select 1 from archive_record_source a where a.src_id = s.id)
                     or exists (select 1 from observation_link l where l.src_id = s.id)))))
             from document d where d.profile_id = $1",
            documents::scope_sql(),
            documents::sensitive_document_sql("d.id")
        )))
        .bind(profile)
        .bind(reach.sensitive_summary)
        .bind(&LEGACY_NOTE_KINDS[..])
        .fetch_all(conn)
        .await?;
        Ok(rows
            .into_iter()
            .filter(|(_, scope, sensitive, private, beyond_records)| {
                let closed = match scope.as_str() {
                    // a genome file is sensitive whatever was read from it
                    "read:genome" => !reach.genome_files,
                    // A device file goes to every manager of the profile (`opens`). One that is sensitive
                    // only through the records it holds follows their scope. A sensitive result in it, a
                    // part nobody read, or a note the caller may not read needs the scope of the file. The
                    // cycle import marks its own file with a plain `true`, so there the mark says no more
                    // than its records do. A count comes from another import, and an archive citation
                    // sets `true` for a record of another file: both need the scope of the file.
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

    /// Whether a stored log entry names a hidden id other than those of the genome. Such an entry stays out of a
    /// minor's archive. One that names only hidden genome ids stays in without them ([`shown_for_a_minor`]), as a
    /// missing entry would tell that there is a hidden result.
    pub(super) fn entry_names_other(&self, entry: &Value, hidden: &ProfileIds) -> bool {
        let mut entry = entry.clone();
        for key in ["resource_ids", "src_ids"] {
            if let Some(ids) = entry.get_mut(key).and_then(Value::as_array_mut) {
                ids.retain(|id| !id.as_str().is_some_and(|id| self.genome.contains(id)));
            }
        }
        // the arguments of a call can name one too
        if let Some(args) = entry.get_mut("args_summary")
            && let Some(stored) = args.as_str()
        {
            let others = tokens(stored).filter(|id| !self.genome.contains(*id));
            *args = json!(others.collect::<Vec<_>>().join(" "));
        }
        hidden.names(&entry)
    }

    pub(super) fn row(&self, id: &str) -> bool {
        self.rows.contains(id)
    }

    pub(super) fn document(&self, id: Uuid) -> bool {
        self.documents.contains(&id)
    }

    /// Whether a source's reference holds the digest of a file that does not open here, or its start. Such a source
    /// names its file by any digest: that of a part of the file too, such as a health card's. The file is closed, or it
    /// moved to another profile. A source without a file of its own names one that is gone, unless an open file has the
    /// digest, and so does any source that names a manifest (#633).
    pub(super) fn names_digest(&self, reference: &str, document: Option<Uuid>) -> bool {
        let named = documents::named_digests(reference);
        let by_digest = || named.iter().any(|name| self.open_digests.contains(*name));
        let backed = || match document {
            Some(id) => {
                self.open_documents.contains(&id) && (documents::manifest_digest(reference).is_none() || by_digest())
            }
            None => by_digest(),
        };
        (documents::names_file_digest(reference) && !backed())
            || named.iter().any(|name| self.closed_digests.contains(*name))
    }

    fn closed(&self, id: &Value) -> bool {
        id.as_str()
            .and_then(|id| id.parse().ok())
            .is_some_and(|id| self.document(id))
    }

    /// Where `text` names a closed file: by its id or by its `doc_<day>_<8 hex>` handle. A
    /// `record_document_<digest>` handle does not say which file it means, so with `keyed` it counts.
    fn mentions(&self, text: &str, keyed: bool) -> Vec<Range<usize>> {
        let mut found = Vec::new();
        // no id and no handle is shorter
        if self.documents.is_empty() || text.len() < 20 {
            return found;
        }
        for (hyphen, _) in text.match_indices('-') {
            if let Some(start) = hyphen.checked_sub(8)
                && text.as_bytes().get(start + 13) == Some(&b'-')
                && let Some(id) = text.get(start..start + 36)
                && id.parse().is_ok_and(|id| self.document(id))
            {
                found.push(start..start + 36);
            }
        }
        for (start, _) in text.match_indices("doc_") {
            if let Some((day, _)) = text[start + 4..].split_once('_')
                && day.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && let from = start + 4 + day.len() + 1
                && let Some(hex) = text.get(from..from + 8)
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(first) = u32::from_str_radix(hex, 16)
                && self.documents.iter().any(|id| id.as_fields().0 == first)
            {
                found.push(start..from + 8);
            }
        }
        if keyed {
            const HANDLE: &str = "record_document_";
            for (start, _) in text.match_indices(HANDLE) {
                let digest = text[start + HANDLE.len()..]
                    .bytes()
                    .take_while(u8::is_ascii_alphanumeric)
                    .count();
                found.push(start..start + HANDLE.len() + digest);
            }
        }
        found.sort_by_key(|place| place.start);
        found
    }

    pub(super) fn names_document(&self, text: &str) -> bool {
        !self.mentions(text, true).is_empty()
    }

    /// Take the closed files out of a stored row or a resource, wherever it names one. A column keeps
    /// its place: an id alone reads as null, any other word as empty. Inside a column, and with
    /// `whole` in the object itself, the key or the element goes, because an empty one would tell.
    pub(super) fn forget_documents(&self, v: &mut Value, whole: bool, keyed: bool) {
        if self.documents.is_empty() {
            return;
        }
        match v {
            Value::Object(columns) if !whole => {
                for column in columns.values_mut() {
                    if self.forget_inside(column, keyed)
                        && let Some(text) = column.as_str()
                    {
                        *column = match text.parse::<Uuid>() {
                            Ok(_) => Value::Null,
                            Err(_) => json!(""),
                        };
                    }
                }
            }
            _ => {
                self.forget_inside(v, keyed);
            }
        }
    }

    /// True when `v` itself is only the name of a closed file, or held nothing else.
    fn forget_inside(&self, v: &mut Value, keyed: bool) -> bool {
        match v {
            Value::String(text) => {
                let places = self.mentions(text, keyed);
                if places.is_empty() || !text.contains(char::is_whitespace) {
                    return !places.is_empty();
                }
                // prose keeps its other words
                let mut kept = String::with_capacity(text.len());
                let mut end = 0;
                for place in places {
                    kept.push_str(text.get(end..place.start).unwrap_or_default());
                    end = end.max(place.end);
                }
                kept.push_str(&text[end..]);
                *text = kept;
            }
            Value::Array(items) => {
                let before = items.len();
                items.retain_mut(|item| !self.forget_inside(item, keyed));
                return before > 0 && items.is_empty();
            }
            Value::Object(fields) => {
                let before = fields.len();
                fields.retain(|key, field| self.mentions(key, keyed).is_empty() && !self.forget_inside(field, keyed));
                return before > 0 && fields.is_empty();
            }
            _ => {}
        }
        false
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
        self.rows.contains(id) || self.names_document(id) || self.references.contains(&format!("{resource}/{id}"))
    }

    /// A stored row as the caller may have it, or None when it traces a hidden record.
    pub(super) fn raw_row(&self, table: &str, mut row: Value) -> Option<Value> {
        if table == "audit_event" {
            without_landed(&mut row);
        }
        if table == "audit_event"
            && documents::import_transfer::logs_a_size(row["action"].as_str(), row["resource_type"].as_str())
        {
            row["args_summary"] = Value::Null;
        }
        if table == "audit_event" && row["tool"] == documents::import_transfer::APPEND_TOOL {
            row["arg_bytes"] = Value::Null;
        }
        if table == "audit_event"
            && row["resource_type"] == "upload"
            && let Some(digests) = row.get_mut("resource_ids").and_then(Value::as_array_mut)
        {
            for digest in digests {
                if !digest.as_str().is_some_and(|d| self.digests.shows(d)) {
                    *digest = json!("");
                }
            }
        }
        if table == "src" {
            let file = row["document_id"].as_str().and_then(|id| id.parse().ok());
            for key in ["import_ref", "fhir_bundle_key"] {
                if row[key].as_str().is_some_and(|r| self.names_digest(r, file)) {
                    row[key] = Value::Null;
                }
            }
        }
        let Some(reach) = self.reach else {
            return Some(row);
        };
        if table == "genome_dataset" && !reach.genome_files {
            without_digests(&mut row);
        }
        match table {
            "audit_event" if self.audit_traces(&row, reach) => return None,
            "genome_finding_withdrawal" if row["fact_id"].as_str().is_some_and(|id| self.withdrawals.contains(id)) => {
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
            "review_item" => return self.review_row(row),
            "src" => {
                // the writer empties the place in a file it left out together with the link to it
                let document = row["document_id"].take();
                self.forget_documents(&mut row, false, true);
                row["document_id"] = document;
                return Some(row);
            }
            "state_snapshot" | "audit_event" => {}
            _ => {
                if let Some(fields) = row.as_object_mut() {
                    self.clear_links(fields);
                }
            }
        }
        if table != "audit_event" {
            self.forget_documents(&mut row, false, true);
        }
        Some(row)
    }

    /// A review item without the closed files, or None when it is about one. An agent's proposal shows
    /// in the app whatever its session read, so it stays. A proposed change does not (`review_shown`).
    fn review_row(&self, mut row: Value) -> Option<Value> {
        if self.closed(&row["document_id"]) || proposal_evidence(row.get("payload")).any(|id| self.document(id)) {
            return None;
        }
        let change = row["kind"] == MCP_CHANGE_KIND;
        let duplicate = row["kind"] == "near_duplicate";
        let nothing_read = row["context_documents"].as_array().is_none_or(Vec::is_empty);
        // The ids a change read, or requires, say which files its handles mean. An older one with a
        // label and without those ids does not show in the app either.
        if change
            && nothing_read
            && row
                .pointer("/payload/draft/fields/label_document_id")
                .and_then(Value::as_str)
                .is_some_and(|label| self.names_document(label))
        {
            return None;
        }
        let stored = row.clone();
        self.empty_links(&mut row["payload"]);
        self.forget_documents(&mut row, false, !change);
        // a copy of a closed file, with the link emptied, would tell that there is such a file
        if (change || duplicate) && row != stored {
            return None;
        }
        if !nothing_read && row["context_documents"].as_array().is_some_and(Vec::is_empty) {
            row["context_documents"] = Value::Null;
        }
        Some(row)
    }

    /// Empty the links of an item's payload to a closed file. They are there for a fact without a file too, so
    /// one that is gone would tell.
    fn empty_links(&self, v: &mut Value) {
        match v {
            Value::Object(fields) => {
                for (key, field) in fields.iter_mut() {
                    if matches!(key.as_str(), "document_id" | "old_document_id") && self.closed(field) {
                        *field = Value::Null;
                    } else {
                        self.empty_links(field);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.empty_links(item)),
            _ => {}
        }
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
    fn the_name_of_a_closed_file_goes_wherever_it_stands() {
        let (closed, open) = (Uuid::from_u128(7 << 96), Uuid::from_u128(8 << 96));
        let withheld = Withheld {
            documents: HashSet::from([closed]),
            reach: Some(NO_RECORDS),
            ..Withheld::default()
        };
        for named in [
            closed.to_string(),
            closed.to_string().to_uppercase(),
            format!("export-{closed}-p1"),
            format!("https://example.invalid/{closed}_1?x=1"),
            "doc_2026-05-01_00000007".into(),
            "doc_undated_00000007_p1".into(),
            "record_document_synthetic".into(),
        ] {
            assert!(withheld.names_document(&named), "{named}");
        }
        for other in [
            open.to_string(),
            "doc_2026-05-01_00000008".into(),
            "2026-05-01T10:00:00.000000+00:00".into(),
            "See doc_info for ref_00000007".into(),
            "doc_undated_+0000007".into(),
            "Synthetic é-é-é-é-é words with - hyphens".into(),
        ] {
            assert!(!withheld.names_document(&other), "{other}");
        }
        let mut row = json!({
            "document_id": closed, "body": format!("https://example.invalid/{closed}"),
            "text": format!("Read {closed}, then {open}."),
            "flags": {"parent_document": closed, "read": [closed, open], "pages": 2},
            "note": [{"text": format!("export-{closed}")}],
        });
        let mut resource = row.clone();
        withheld.forget_documents(&mut row, false, true);
        let text = format!("Read , then {open}.");
        let flags = json!({"read": [open], "pages": 2});
        assert_eq!(
            row,
            json!({"document_id": null, "body": "", "text": text, "flags": flags, "note": []})
        );
        withheld.forget_documents(&mut resource, true, true);
        assert_eq!(resource, json!({"text": text, "flags": flags}));
    }

    /// #635: no archive names the document and the job of an accepted upload, also not a full one. Without them the
    /// entry stays when the document is hidden: its absence would tell that there is one.
    #[test]
    fn a_hidden_document_keeps_the_entry_of_its_accepted_upload() {
        let closed = Uuid::from_u128(7);
        let mut hidden = ProfileIds::default();
        hidden.hide(closed.to_string());
        for reach in [None, Some(NO_RECORDS)] {
            let withheld = Withheld {
                documents: HashSet::from([closed]),
                reach,
                ..Withheld::default()
            };
            let shown = |action: &str, ids: Value| {
                let entry = json!({"action": action, "resource_type": "import_transfer", "resource_ids": ids});
                withheld.raw_row("audit_event", entry).unwrap_or_default()
            };
            for ids in [
                json!(["upload", "proposal", closed, "9"]),
                json!(["upload", "proposal"]),
            ] {
                let entry = shown("mcp_change_apply", ids);
                assert_eq!(entry["resource_ids"], json!(["upload", "proposal"]), "{reach:?}");
                assert!(!hidden.names(&entry), "{reach:?}");
            }
            let other = json!(["upload", "proposal", closed]);
            let entry = shown("import_status", other.clone());
            assert_eq!(entry["resource_ids"], other, "{reach:?}");
            assert!(hidden.names(&entry), "{reach:?}");
        }
    }

    #[test]
    fn a_reference_to_a_hidden_record_leaves_its_resource() {
        let closed = Uuid::from_u128(7);
        let withheld = Withheld {
            references: HashSet::from(["Condition/c-7".to_string()]),
            documents: HashSet::from([closed]),
            reach: Some(NO_RECORDS),
            ..Withheld::default()
        };
        let mut visit = json!({
            "resourceType": "Encounter",
            "diagnosis": [{"condition": {"reference": "https://fhir.example/r4/Condition/c-7/_history/2"}}],
            "reasonReference": [{"reference": "Condition/c-7"}, {"reference": "Condition/c-8"}],
            "location": [],
            "contained": [{"reference": format!("DocumentReference/{closed}")}],
        });
        assert!(!withheld.unreference(&mut visit));
        assert_eq!(
            visit,
            json!({"resourceType": "Encounter", "reasonReference": [{"reference": "Condition/c-8"}], "location": []})
        );
    }
}
