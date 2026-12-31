//! What one caller may see on one profile, and a last pass over every response that drops any cited
//! fact the caller cannot read, whoever built the response (`mcp/gate.py`).
//!
//! ```text
//! effective scopes = token.scopes ∩ grant.categories − profile.locks   (core::access)
//! ```
//!
//! A fact is hidden when its table needs a scope the caller lacks, when it is sensitive and the
//! caller lacks read:sensitive, when it is a sensitive genome finding and the profile's agents switch
//! is off, when the minor rule withholds it, or when it belongs to another profile. Hidden facts are
//! counted in `withheld`, never described.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::Result;
use ownhealth_core::access::Permission;
use ownhealth_core::issuer::HiddenSources;
use ownhealth_core::lifecycle::closed_versions;
use ownhealth_core::records::KINDS;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::envelope::src_values;

pub fn obs_category_scope(category: Option<&str>) -> &'static str {
    match category {
        Some("vital-signs" | "survey" | "exam") => "read:vitals",
        Some("activity") => "read:wearables",
        _ => "read:labs",
    }
}

/// Follow corrections, linked records (even withdrawn ones) and the evidence retained
/// on accepted proposals. UNION stops cycles when sources are shared between versions.
/// Only static table names and registry paths enter this query.
pub(crate) async fn inherited_sources(conn: &mut PgConnection, ids: &[String]) -> Result<Vec<(String, String)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut edges = Vec::new();
    for table in INHERITING_TABLES
        .into_iter()
        .chain(ownhealth_core::health_log::tables())
    {
        let log = ownhealth_core::health_log::kind_for_table(table);
        let kinds = if log.is_some() || matches!(table, "cycle_entry" | "cycle_interval") {
            "'agent_proposal', 'manual'"
        } else {
            "'agent_proposal'"
        };
        edges.push(format!(
            "select p.src_id from {table} t join {table} p on p.id = t.supersedes
             where t.src_id = i.src_id and s.kind in ({kinds})"
        ));
        if table == "cycle_entry" {
            edges.push(format!(
                "select l.src_id from cycle_entry t join cycle_source_link l
                 on l.entry_id = t.id and l.profile_id = t.profile_id
                 where t.src_id = i.src_id and {}",
                ownhealth_core::cycle_history::live_link_sql("l")
            ));
        } else if table == "cycle_interval" {
            edges.push(format!(
                "select l.src_id from cycle_interval t join cycle_source_link l
                 on l.interval_id = t.id and l.profile_id = t.profile_id
                 where t.src_id = i.src_id and {}",
                ownhealth_core::cycle_history::live_link_sql("l")
            ));
        }
        if let Some(spec) = log {
            for link in spec.link_fields() {
                edges.push(format!(
                    "select p.src_id from {table} t join {} p on {} and p.profile_id = t.profile_id
                     where t.src_id = i.src_id",
                    link.target.table,
                    link.matches_sql("t", "p.id")
                ));
            }
            edges.push(format!(
                "select unnest(r.context_src_ids) from {table} t join review_item r on r.profile_id = t.profile_id
                 and r.kind = 'mcp_change' and r.status = 'accepted' and t.id = any(r.result_ids)
                 where t.src_id = i.src_id and s.kind = 'agent_proposal' and s.import_ref = 'proposal#' || r.id::text"
            ));
        }
    }
    let sql = format!(
        "with recursive inherited(root, src_id) as (
        select id, id from unnest($1::text[]) id
        union
        select i.root, edge.src_id from inherited i join src s on s.id = i.src_id
        cross join lateral ({}) edge(src_id)
    ) select root, src_id from inherited where root <> src_id order by root, src_id",
        edges.join(" union all ")
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql)).bind(ids).fetch_all(conn).await?)
}

const RECORD_TABLES: [&str; 9] = [
    "condition",
    "medication_statement",
    "allergy",
    "immunization",
    "procedure",
    "encounter",
    "imaging_study",
    "appointment",
    "supplement_plan",
];

pub const READ_SCOPES: [&str; 6] = [
    "read:summary",
    "read:labs",
    "read:vitals",
    "read:wearables",
    "read:records",
    "read:genome",
];

/// Every table that holds a fact with its source and a lifecycle status: a source still backs a live
/// fact when one of these rows names it while provisional or current. A test checks this list against
/// the schema, so a new table of facts cannot be left out.
pub const FACT_TABLES: [&str; 23] = [
    "allergy",
    "appointment",
    "care_directive",
    "condition",
    "corroborated_fact",
    "cycle_entry",
    "cycle_interval",
    "dose_event",
    "encounter",
    "family_edge",
    "family_member",
    "genome_dataset",
    "genome_finding",
    "imaging_study",
    "immunization",
    "medication_statement",
    "note",
    "observation",
    "pregnancy_episode",
    "prevention_answer",
    "procedure",
    "supplement_plan",
    "wearable_derived_day",
];

/// SQL that is true when source `src` (a column or expression) still backs a provisional or current
/// fact in any of [`FACT_TABLES`].
fn backs_live_fact_sql(src: &str) -> String {
    let checks: Vec<String> = FACT_TABLES
        .iter()
        .map(|t| {
            format!("exists (select 1 from {t} f where f.src_id = {src} and f.status in ('provisional', 'current'))")
        })
        .collect();
    format!("({})", checks.join(" or "))
}

/// Every category a document can carry: an unextracted page can hold any of them (mcp.md 5.7).
const PAGE_ALL_SCOPES: [&str; 5] = [
    "read:labs",
    "read:vitals",
    "read:records",
    "read:genome",
    "read:sensitive",
];

/// 'read:labs' -> 'labs', the word used in withheld.by_scope.
pub fn scope_label(scope: &str) -> String {
    scope.split_once(':').map_or(scope, |(_, l)| l).to_string()
}

/// The genome gate of one caller on one profile (Python `genome.Gate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenomeGate {
    pub include_sensitive: bool,
    pub minor: bool,
}

/// Sensitive genome facts need the agents switch, read:genome and read:sensitive (mcp.md 9.7).
pub fn genome_gate(perm: &Permission, as_of: NaiveDate, age_of_majority: i32) -> GenomeGate {
    GenomeGate {
        include_sensitive: perm.profile.genome_sensitive_agents && perm.may_read_sensitive("read:genome"),
        minor: perm.profile.is_minor_now_or_on(as_of, age_of_majority),
    }
}

/// The same gate in lane D's shape.
pub fn lane_gate(perm: &Permission, gate: GenomeGate) -> ownhealth_genome::Gate {
    let mut lane = ownhealth_genome::Gate::new(gate.include_sensitive, gate.minor);
    lane.surface = "mcp".into();
    lane.genome = perm.has("read:genome");
    lane.raw = perm.has("read:genome_raw");
    lane
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Scope(String),
    // Collections may report the missing scope. A lookup by source handle answers unknown.
    PrivateRecordScope,
    Sensitive,
    Minor,
    Foreign,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Withheld {
    pub sensitive: i64,
    /// Counted while an answer is put together. The envelope says 1 or 0: whether the rule applies to the person.
    pub minor_rule: i64,
    pub by_scope: BTreeSet<String>,
    /// Days of wearable data from a provider whose terms keep it from agents
    /// (`data/connectors/providers.yaml`); in the envelope only when there are some.
    pub vendor_terms: i64,
    /// The answer gives [`NOT_TOLD`] in place of both counts: a number would tell whether a hidden finding exists.
    pub untold: bool,
}

/// Stands in place of a withheld count in an answer that may not tell whether a hidden finding exists.
pub const NOT_TOLD: &str = "not_told";

impl Withheld {
    pub(crate) fn record(&mut self, why: &Why) {
        match why {
            Why::Scope(l) => {
                self.by_scope.insert(l.clone());
            }
            Why::PrivateRecordScope => {
                self.by_scope.insert(scope_label("read:records"));
            }
            Why::Sensitive => self.sensitive += 1,
            Why::Minor => self.minor_rule += 1,
            // a foreign fact is dropped and not counted: its existence is not this profile's business
            Why::Foreign => {}
        }
    }

    pub fn merge(&mut self, other: Option<&Value>) {
        let Some(o) = other else { return };
        let num = |k: &str| match o.get(k) {
            Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
            Some(Value::Bool(b)) => i64::from(*b),
            _ => 0,
        };
        self.sensitive += num("sensitive");
        self.minor_rule += num("minor_rule");
        self.vendor_terms += num("vendor_terms");
        self.untold |= o.get("sensitive").and_then(Value::as_str) == Some(NOT_TOLD);
        if let Some(a) = o.get("by_scope").and_then(Value::as_array) {
            self.by_scope
                .extend(a.iter().filter_map(|v| v.as_str().map(str::to_string)));
        }
    }

    pub fn as_map(&self) -> Map<String, Value> {
        let count = |n: i64| if self.untold { json!(NOT_TOLD) } else { json!(n) };
        let Value::Object(mut m) = json!({"sensitive": count(self.sensitive), "by_scope": self.by_scope,
                                          "minor_rule": count(self.minor_rule)})
        else {
            return Map::new();
        };
        if self.vendor_terms > 0 {
            m.insert("vendor_terms".into(), json!(self.vendor_terms));
        }
        m
    }
}

/// src id -> why the caller may not see it. Visible and unknown ids are absent.
pub async fn hidden_reasons(
    conn: &mut PgConnection,
    perm: &Permission,
    gate: GenomeGate,
    src_ids: &[String],
) -> Result<HashMap<String, Why>> {
    hidden_reasons_for(conn, perm, gate, src_ids, false, None).await
}

/// `at` is the instant the read answers for (None: now). A genome finding is withdrawn or not as of
/// that instant, so a historical read sees the findings that were then on file.
pub(crate) async fn hidden_reasons_for(
    conn: &mut PgConnection,
    perm: &Permission,
    gate: GenomeGate,
    src_ids: &[String],
    v2: bool,
    at: Option<DateTime<Utc>>,
) -> Result<HashMap<String, Why>> {
    let mut out: HashMap<String, Why> = HashMap::new();
    if src_ids.is_empty() {
        return Ok(out);
    }
    let pid = perm.profile.id;
    let ids: Vec<&str> = src_ids.iter().map(String::as_str).collect();
    // the first reason wins, except that a foreign profile always wins
    fn hide(out: &mut HashMap<String, Why>, sid: &str, why: Why) {
        if !out.contains_key(sid) || why == Why::Foreign {
            out.insert(sid.to_string(), why);
        }
    }
    let need = |out: &mut HashMap<String, Why>, sid: &str, scope: &str| {
        if !perm.scopes.contains(scope) {
            hide(out, sid, Why::Scope(scope_label(scope)));
        }
    };
    let foreign = |p: Option<Uuid>| p.is_some_and(|p| p != pid);

    type SrcRow = (String, String, Option<Uuid>, Option<Uuid>, Option<Uuid>, bool, bool);
    let rows: Vec<SrcRow> = sqlx::query_as(
        "select s.id, s.kind, s.profile_id, s.document_id, d.profile_id, s.document_detached, \
         (s.import_ref like 'archive:%') is true \
         from src s left join document d on d.id = s.document_id where s.id = any($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    // archive sources need the corroboration check below; most calls cite none and skip that query
    let mut archive = false;
    for (id, kind, profile_id, doc_id, doc_profile_id, detached, from_archive) in rows {
        archive |= from_archive;
        if detached || foreign(profile_id) || (doc_id.is_some() && doc_profile_id != Some(pid)) {
            hide(&mut out, &id, Why::Foreign);
        }
        if kind == "genome_facts" {
            need(&mut out, &id, "read:genome");
        }
    }

    let attached = if archive {
        sqlx::query_as::<_, ownhealth_core::archive::Corroboration>(
            "select c.src_id, c.record_id, c.profile_id, d.id as document_id, c.category, c.sensitivity
             from corroborated_fact c join src s on s.id = c.src_id
             left join document d on d.id = s.document_id and d.profile_id = c.profile_id and d.status = 'active'
             where c.src_id = any($1) and s.import_ref like 'archive:%'",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    let docs: Vec<_> = attached.iter().filter_map(|r| r.document_id).collect();
    let opened = ownhealth_core::documents::files_open(conn, perm, &docs).await?;
    for row in attached {
        let scope = row
            .category
            .as_deref()
            .map_or("read:records", ownhealth_core::observations::category_scope);
        // gate: labels of a corroborated observation or clinical record, never a relative's
        if row.profile_id != pid || !row.document_id.is_some_and(|d| opened.contains(&d)) {
            hide(&mut out, &row.src_id, Why::Foreign);
        } else if !perm.has(scope) {
            need(&mut out, &row.src_id, scope);
        } else if !row.sensitivity.is_empty() && !perm.may_read_sensitive(scope) {
            hide(&mut out, &row.src_id, Why::Sensitive);
        }
    }

    // A private record's source carries the record's own scope and sensitivity rules.
    let rows: Vec<(String, Uuid, Vec<String>)> = sqlx::query_as(
        "select src_id, profile_id, sensitivity from care_directive where src_id = any($1) \
         union all select src_id, profile_id, sensitivity from cycle_entry where src_id = any($1) \
         union all select src_id, profile_id, sensitivity from cycle_interval where src_id = any($1) \
         union all select src_id, profile_id, array['reproductive']::text[] from cycle_source_link \
         where src_id = any($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (sid, profile_id, sensitivity) in rows {
        // gate: labels of a care directive or cycle entry, never a relative's
        if profile_id != pid {
            hide(&mut out, &sid, Why::Foreign);
        } else if !perm.has("read:records") {
            hide(&mut out, &sid, Why::PrivateRecordScope);
        } else if !sensitivity.is_empty() && !perm.may_read_sensitive("read:records") {
            hide(&mut out, &sid, Why::Sensitive);
        }
    }

    // a current row has no later version
    let replaced = "case when status <> 'current' then id end";
    type Cited = (String, Uuid, String, Vec<String>, Option<Uuid>);
    let rows: Vec<Cited> = sqlx::query_as(AssertSqlSafe(format!(
        "select src_id, profile_id, category, sensitivity, {replaced} from observation where src_id = any($1)"
    )))
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let earlier: Vec<Uuid> = rows.iter().filter_map(|(.., id)| *id).collect();
    let closed = closed_versions(&mut *conn, "observation", &earlier, |category| {
        perm.may_read_sensitive(obs_category_scope(category))
    })
    .await?;
    for (sid, profile_id, category, sensitivity, earlier) in rows {
        if profile_id != pid {
            hide(&mut out, &sid, Why::Foreign);
        }
        let scope = obs_category_scope(Some(&category));
        need(&mut out, &sid, scope);
        // gate: labels of an observation and its later versions, never a relative's
        if (!sensitivity.is_empty() && !perm.may_read_sensitive(scope))
            || earlier.is_some_and(|id| closed.contains(&id))
        {
            hide(&mut out, &sid, Why::Sensitive);
        }
    }

    let sensitive_records = perm.may_read_sensitive("read:records");
    for table in RECORD_TABLES.into_iter().chain(ownhealth_core::health_log::tables()) {
        let sens = if table == "imaging_study" {
            "'{}'::text[]".into()
        } else if let Some(spec) = ownhealth_core::health_log::kind_for_table(table) {
            spec.sensitivity_sql("t")
        } else {
            "t.sensitivity".into()
        };
        let clinical = KINDS.iter().any(|(_, t)| *t == table);
        let replaced = if clinical { replaced } else { "null::uuid" };
        let sql = format!("select src_id, profile_id, {sens}, {replaced} from {table} t where src_id = any($1)");
        let rows: Vec<(String, Uuid, Vec<String>, Option<Uuid>)> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
        let earlier: Vec<Uuid> = rows.iter().filter_map(|(.., id)| *id).collect();
        let closed = closed_versions(&mut *conn, table, &earlier, |_| sensitive_records).await?;
        for (sid, profile_id, sensitivity, earlier) in rows {
            if profile_id != pid {
                hide(&mut out, &sid, Why::Foreign);
            }
            need(&mut out, &sid, "read:records");
            // gate: labels of a clinical record and its later versions, never a relative's
            if (!sensitivity.is_empty() && !sensitive_records) || earlier.is_some_and(|id| closed.contains(&id)) {
                hide(&mut out, &sid, Why::Sensitive);
            }
        }
    }

    // A manual observation and its optional journal note can share the observation's source.
    // get_source resolves that ID to the observation, so the attachment's scope is separate.
    let rows: Vec<(String, Uuid, String, Vec<String>)> = sqlx::query_as(
        "select n.src_id, n.profile_id, n.kind, n.sensitivity from note n where n.src_id = any($1) \
         and (not $2 or n.attach_to is distinct from n.src_id or not exists \
              (select 1 from observation o where o.src_id = n.src_id and o.profile_id = n.profile_id))",
    )
    .bind(&ids)
    .bind(v2)
    .fetch_all(&mut *conn)
    .await?;
    for (sid, profile_id, kind, sensitivity) in rows {
        if profile_id != pid {
            hide(&mut out, &sid, Why::Foreign);
        } else if ownhealth_core::notes::read_scope(&kind) == "read:records" {
            // gate: labels of a note, never a relative's
            if !perm.has("read:records") {
                hide(&mut out, &sid, Why::PrivateRecordScope);
            } else if !sensitivity.is_empty() && !perm.may_read_sensitive("read:records") {
                hide(&mut out, &sid, Why::Sensitive);
            }
        } else {
            need(&mut out, &sid, "read:summary");
            // gate: labels of a note, never a relative's
            if !sensitivity.is_empty() && !perm.may_read_sensitive("read:summary") {
                hide(&mut out, &sid, Why::Sensitive);
            }
        }
    }

    // A finding the person withdrew is unknown to an agent, even by a source handle it kept from before.
    // Withdrawn as of the read's instant: a read as of a day before the withdrawal still cites it.
    let on_file = ownhealth_genome::withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "select f.src_id, f.profile_id, f.sensitive, f.adult_onset, f.carrier, {} from genome_finding f \
         where f.src_id = any($1)",
        ownhealth_genome::withdrawal::withdrawn_sql("f", "$2", on_file)
    );
    let rows: Vec<(String, Uuid, bool, bool, bool, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(&ids)
        .bind(at)
        .fetch_all(&mut *conn)
        .await?;
    for (sid, profile_id, sensitive, adult_onset, carrier, withdrawn) in rows {
        if profile_id != pid || withdrawn {
            hide(&mut out, &sid, Why::Foreign);
        }
        need(&mut out, &sid, "read:genome");
        // the minor rule first: a hidden result of a child is never counted as a sensitive one
        if gate.minor && (adult_onset || sensitive || carrier) {
            hide(&mut out, &sid, Why::Minor);
        } else if sensitive && !gate.include_sensitive {
            hide(&mut out, &sid, Why::Sensitive);
        }
    }

    let rows: Vec<(String, Uuid)> =
        sqlx::query_as("select src_id, profile_id from genome_dataset where src_id = any($1)")
            .bind(&ids)
            .fetch_all(&mut *conn)
            .await?;
    for (sid, profile_id) in rows {
        if profile_id != pid {
            hide(&mut out, &sid, Why::Foreign);
        }
        need(&mut out, &sid, "read:genome");
    }

    let relatives: Vec<(String, Uuid, bool, bool)> = sqlx::query_as(
        "select src_id, profile_id, sensitive, unavailable from family_member_access where src_id = any($1)
         union all
         select src_id, profile_id, sensitive, unavailable from family_ancestor_revision_access where src_id = any($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    // an edge's endpoint reads as the family read shows it: an older version of a shared link stays
    // available while its profile has a visible link to the same ancestor, so an edge a relink moved
    // keeps its source on a resumed page (#328 review round 14)
    let edges: Vec<(String, Uuid, bool, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select e.src_id, e.profile_id, f.sensitive or coalesce(t.sensitive, false),
             (f.unavailable and not {from_visible}) or coalesce(t.unavailable and not {to_visible}, false)
         from family_edge e
         join family_member_access f on f.id = e.from_member_id
         left join family_member_access t on t.id = e.to_member_id
         where e.src_id = any($1)",
        from_visible = ownhealth_core::family::shared::endpoint_visible_of("f.id"),
        to_visible = ownhealth_core::family::shared::endpoint_visible_of("t.id"),
    )))
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (sid, profile_id, sensitive, unavailable) in relatives.into_iter().chain(edges) {
        if profile_id != pid || unavailable {
            hide(&mut out, &sid, Why::Foreign);
        }
        need(&mut out, &sid, "read:records");
        if sensitive && !perm.may_read_sensitive("read:records") {
            hide(&mut out, &sid, Why::Sensitive);
        }
    }
    Ok(out)
}

/// Of `src_ids`, the ones hidden from the caller, by what they still count for in the name of a lab group
/// (issue 627). One that lacks a scope can only hide the lab: the answer says that scope withholds results,
/// and a lab the caller may not see must stay hidden. One that lacks a scope and is also sensitive is hidden
/// for the scope, the first reason found, and counts the same way. Any other counts as if it were not there.
pub(crate) async fn unnamed_sources(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: GenomeGate,
    src_ids: &[String],
    v2: bool,
    at: Option<DateTime<Utc>>,
) -> Result<HiddenSources> {
    let mut out = HiddenSources::default();
    for (id, why) in hidden_reasons_for(conn, perm, policy, src_ids, v2, at).await? {
        match why {
            Why::Scope(_) | Why::PrivateRecordScope => out.withheld.push(id),
            Why::Sensitive | Why::Minor | Why::Foreign => out.ignored.push(id),
        }
    }
    Ok(out)
}

pub(crate) async fn hidden_v2_reasons(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: GenomeGate,
    src_ids: &[String],
    profile_source: Option<&str>,
    at: Option<DateTime<Utc>>,
) -> Result<HashMap<String, Why>> {
    let mut hidden = hidden_reasons_for(&mut *conn, perm, policy, src_ids, true, at).await?;
    if !src_ids.is_empty() {
        let found: HashSet<String> = sqlx::query_scalar("select id from src where id = any($1)")
            .bind(src_ids)
            .fetch_all(conn)
            .await?
            .into_iter()
            .collect();
        for id in src_ids {
            if !found.contains(id) && profile_source != Some(id.as_str()) {
                hidden.insert(id.clone(), Why::Foreign);
            }
        }
    }
    Ok(hidden)
}

/// The record tables whose agent corrections inherit the fields they do not change: the source of
/// each earlier version still decides who may read those fields ([`inherited_sources`] adds the
/// health-log tables, which also follow manual corrections and linked records).
pub(crate) const INHERITING_TABLES: [&str; 4] = ["appointment", "supplement_plan", "cycle_entry", "cycle_interval"];

/// Record sources must also point only to documents the caller can open. An unreadable
/// document contributes no withheld count, so it cannot reveal the existence of a record.
pub(crate) async fn hidden_v2_record_sources(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: GenomeGate,
    src_ids: &[String],
) -> Result<HashMap<String, Why>> {
    if src_ids.is_empty() {
        return Ok(HashMap::new());
    }
    // A proposal correction inherits fields from the previous version. Its own citation identifies
    // the proposal, and the earlier citations still govern access to those inherited fields.
    let inherited = inherited_sources(conn, src_ids).await?;
    let sources: BTreeSet<_> = src_ids
        .iter()
        .chain(inherited.iter().map(|(_, ancestor)| ancestor))
        .cloned()
        .collect();
    let sources: Vec<_> = sources.into_iter().collect();
    let mut hidden = hidden_v2_reasons(&mut *conn, perm, policy, &sources, None, None).await?;
    let visible = crate::tools::records::visible_record_source_ids(conn, perm, &sources).await?;
    for id in sources {
        if !visible.contains(&id) {
            hidden.insert(id, Why::Foreign);
        }
    }
    for (source, ancestor) in inherited {
        if crate::tools::source::is_profile_source(&ancestor) && perm.has("read:summary") {
            continue;
        }
        if let Some(reason) = hidden.get(&ancestor).cloned() {
            // Unreadable files and providers always take precedence over countable labels.
            if reason == Why::Foreign || !hidden.contains_key(&source) {
                hidden.insert(source, reason);
            }
        }
    }
    let roots: BTreeSet<_> = src_ids.iter().collect();
    hidden.retain(|source, _| roots.contains(source));
    Ok(hidden)
}

/// Apply the record source gate outside the read pipeline.
pub async fn hidden_record_sources(
    conn: &mut PgConnection,
    perm: &Permission,
    src_ids: &[String],
) -> Result<HashMap<String, Why>> {
    if src_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let majority = ownhealth_core::access::majority(&mut *conn, perm.profile.household_id).await?;
    let policy = genome_gate(perm, ownhealth_core::access::today(), majority);
    hidden_v2_record_sources(conn, perm, policy, src_ids).await
}

/// Why the fact cites a source the caller may not see: its own `src`, the one its drug
/// guidance comes from (`guidance_src`), or one it rests on (`based_on`).
fn cites<'h>(node: &Value, hidden: &'h HashMap<String, Why>) -> Option<&'h Why> {
    let node = node.as_object()?;
    // the drug guidance of a finding can come from another source than the finding
    let cited = ["src", "guidance_src", "based_on"];
    why_hidden(
        cited
            .into_iter()
            .filter_map(|field| node.get(field))
            .flat_map(src_values),
        hidden,
    )
}

/// Why a fact that rests on all of `srcs` is hidden, if one of them is. A foreign source wins over every
/// other reason: the fact is then not counted, because a count would say that it exists.
pub(crate) fn why_hidden<S: AsRef<str>>(
    srcs: impl IntoIterator<Item = S>,
    hidden: &HashMap<String, Why>,
) -> Option<&Why> {
    let mut first = None;
    for why in srcs.into_iter().filter_map(|src| hidden.get(src.as_ref())) {
        if *why == Why::Foreign {
            return Some(why);
        }
        first = first.or(Some(why));
    }
    first
}

fn go(node: &Value, hidden: &HashMap<String, Why>, withheld: &mut Withheld) -> Value {
    match node {
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                if let Some(why) = cites(item, hidden) {
                    withheld.record(why);
                    continue;
                }
                out.push(go(item, hidden, withheld));
            }
            Value::Array(out)
        }
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                if !v.is_array()
                    && let Some(why) = cites(v, hidden)
                {
                    withheld.record(why);
                    out.insert(k.clone(), Value::Null);
                    continue;
                }
                out.insert(k.clone(), go(v, hidden, withheld));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// A copy without the facts that cite a hidden source ([`cites`]). List items are removed; a dict field that
/// is itself such a fact becomes null.
pub fn prune(obj: Value, hidden: &HashMap<String, Why>, withheld: &mut Withheld) -> Value {
    if hidden.is_empty() {
        return obj;
    }
    go(&obj, hidden, withheld)
}

/// The page still waits for extraction: an open pending_document item lists it (or lists no pages).
pub async fn page_pending(conn: &mut PgConnection, document_id: Uuid, page_no: i32) -> Result<bool> {
    let sql = format!(
        "select coalesce(bool_or(whole or $2 = any(pages)), false) from ({} and r.document_id = $1 \
         group by r.document_id) pend",
        crate::tools::pending::PENDING_PAGES
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(document_id)
        .bind(page_no)
        .fetch_one(conn)
        .await?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageRefusal {
    Scope(Vec<String>),
    Sensitive,
    Minor,
    Foreign,
}

/// Why the caller may not read one page's text (mcp.md 5.7, 9.7), or None. The caller needs the
/// scope of the document itself. A finished page is then
/// permitted when the caller can read every fact extracted from it (committed or still queued). A
/// page that still holds unextracted content can hold anything, so it needs every category, the
/// agents genome switch, and a profile that is not a minor: a page an open pending_document item
/// lists, and any page with no extracted fact at all (queued for OCR, its pending item dismissed,
/// a document no importer read, every row rejected, or only agent rows the page did not ground).
/// The document-wide sensitivity label is checked by the caller.
pub async fn page_refusal(
    conn: &mut PgConnection,
    perm: &Permission,
    gate: GenomeGate,
    document_id: Uuid,
    page_no: i32,
) -> Result<Option<PageRefusal>> {
    let Some((doc_profile, doc_scope)) =
        ownhealth_core::documents::document_profile_scope(&mut *conn, document_id).await?
    else {
        return Ok(Some(PageRefusal::Foreign));
    };
    if doc_profile != Some(perm.profile.id) {
        return Ok(Some(PageRefusal::Foreign));
    }
    // A page belongs to its document: its header names the issuer, so the document's own scope
    // decides first, whatever the scopes of the facts read from it (`ownhealth_core::issuer`).
    if !perm.scopes.contains(doc_scope) {
        return Ok(Some(PageRefusal::Scope(vec![scope_label(doc_scope)])));
    }
    use ownhealth_core::documents::{GenomeDocumentRefusal, genome_document_refusal};
    if doc_scope == "read:genome"
        && let Some(refusal) = genome_document_refusal(perm, perm.profile.genome_sensitive_agents, gate.minor)
    {
        return Ok(Some(match refusal {
            GenomeDocumentRefusal::Scope(scopes) => PageRefusal::Scope(scopes.into_iter().map(scope_label).collect()),
            GenomeDocumentRefusal::Minor => PageRefusal::Minor,
            GenomeDocumentRefusal::Consent => PageRefusal::Sensitive,
        }));
    }
    // A source a former owner of the document accepted from this page stays for provenance, but once
    // the move withdrew its facts it says nothing about the page for the new owner: it is left out, or
    // it would answer Foreign forever (#396). A former owner's source that still backs a live fact
    // stays and keeps the page refused.
    let sources: Vec<(String, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "select s.id, ((s.import_ref like 'archive:%' and s.import_ref not like 'archive:review:%')
                     or (s.kind = 'agent_proposal' and s.bbox is null)) is true
         from src s join document d on d.id = s.document_id
         where s.document_id = $1 and s.page_no = $2
           and (s.profile_id is null or s.profile_id = d.profile_id or {live})",
        live = backs_live_fact_sql("s.id"),
    )))
    .bind(document_id)
    .bind(page_no)
    .fetch_all(&mut *conn)
    .await?;
    // rows read from the page that wait in the review queue are on the page too
    let queued: Vec<Option<Value>> = sqlx::query_scalar(
        "select payload->'observation' from review_item where document_id = $1 and status = 'open' \
         and kind = 'candidate_row' and coalesce(payload->>'page_no', payload->'src'->>'page_no') = $2",
    )
    .bind(document_id)
    .bind(page_no.to_string())
    .fetch_all(&mut *conn)
    .await?;
    // Sidecar links are evidence for their selected facts. They do not index the rest of the page.
    // Neither does an accepted agent row the page did not ground: its page is only the agent's claim.
    let unextracted = sources.iter().all(|(_, sidecar)| *sidecar) && queued.is_empty();
    if unextracted || page_pending(&mut *conn, document_id, page_no).await? {
        let missing: Vec<String> = PAGE_ALL_SCOPES
            .iter()
            .filter(|s| !perm.scopes.contains(**s))
            .map(|s| scope_label(s))
            .collect();
        if !missing.is_empty() {
            return Ok(Some(PageRefusal::Scope(missing)));
        }
        if gate.minor {
            return Ok(Some(PageRefusal::Minor));
        }
        if !gate.include_sensitive {
            return Ok(Some(PageRefusal::Sensitive));
        }
    }
    let src_ids: Vec<_> = sources.into_iter().map(|(id, _)| id).collect();
    let mut reasons: Vec<Why> = hidden_reasons(&mut *conn, perm, gate, &src_ids)
        .await?
        .into_values()
        .collect();
    for obs in queued {
        let obs = obs.unwrap_or(Value::Null);
        let scope = obs_category_scope(obs.get("category").and_then(Value::as_str));
        if !perm.scopes.contains(scope) {
            reasons.push(Why::Scope(scope_label(scope)));
        }
        // gate: labels of a queued observation, never a relative's
        if obs.get("sensitivity").is_some_and(crate::envelope::truthy) && !perm.may_read_sensitive(scope) {
            reasons.push(Why::Sensitive);
        }
    }
    if reasons.contains(&Why::Foreign) {
        return Ok(Some(PageRefusal::Foreign));
    }
    let scopes: BTreeSet<String> = reasons
        .iter()
        .filter_map(|r| match r {
            Why::Scope(l) => Some(l.clone()),
            Why::PrivateRecordScope => Some(scope_label("read:records")),
            _ => None,
        })
        .collect();
    if !scopes.is_empty() {
        return Ok(Some(PageRefusal::Scope(scopes.into_iter().collect())));
    }
    if reasons.contains(&Why::Sensitive) {
        return Ok(Some(PageRefusal::Sensitive));
    }
    if reasons.contains(&Why::Minor) {
        return Ok(Some(PageRefusal::Minor));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_finding_with_guidance_from_a_hidden_source_is_withheld() {
        let hidden = HashMap::from([("src_b".to_string(), Why::Sensitive)]);
        let finding = |guidance_src: Value| json!({"src": "src_a", "guidance_src": guidance_src});
        let mut withheld = Withheld::default();
        let all = [finding(json!("src_b")), finding(json!("src_c")), finding(Value::Null)];
        let left = prune(json!({"findings": all}), &hidden, &mut withheld);
        assert_eq!(left, json!({"findings": all[1..]}));
        assert_eq!(withheld.sensitive, 1);
    }

    #[test]
    fn a_fact_that_rests_on_an_earlier_hidden_source_is_withheld() {
        let hidden = HashMap::from([("src_b".to_string(), Why::Sensitive)]);
        let day = |based_on: Value| json!({"src": "src_a", "based_on": based_on});
        let mut withheld = Withheld::default();
        let all = [day(json!(["src_c", "src_b"])), day(json!(["src_c"])), day(Value::Null)];
        let left = prune(json!({"items": all}), &hidden, &mut withheld);
        assert_eq!(left, json!({"items": all[1..]}));
        assert_eq!(withheld.sensitive, 1);
    }

    #[test]
    fn a_foreign_source_in_any_field_is_not_counted() {
        let hidden = HashMap::from([
            ("src_b".to_string(), Why::Sensitive),
            ("src_x".to_string(), Why::Foreign),
        ]);
        for field in ["guidance_src", "based_on"] {
            let mut fact = json!({"src": "src_b"});
            fact[field] = json!("src_x");
            let mut withheld = Withheld::default();
            assert_eq!(prune(json!([fact]), &hidden, &mut withheld), json!([]), "{field}");
            assert_eq!(withheld, Withheld::default(), "{field}");
        }
    }

    #[test]
    fn a_hidden_source_withholds_a_fact_in_each_field_that_cites_it() {
        let hidden = HashMap::from([("src_b".to_string(), Why::Sensitive)]);
        for field in ["src", "guidance_src", "based_on"] {
            let mut fact = json!({"src": "src_a"});
            fact[field] = json!(["src_b"]);
            let mut withheld = Withheld::default();
            assert_eq!(prune(json!([fact]), &hidden, &mut withheld), json!([]), "{field}");
            assert_eq!(withheld.sensitive, 1, "{field}");
        }
    }
}
