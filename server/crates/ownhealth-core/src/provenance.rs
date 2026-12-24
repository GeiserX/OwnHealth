//! Provenance: every fact points to one `src` row, and its id is the citation id over MCP
//! (`core/provenance.py`).
//!
//! A document value needs document, page and bbox; an import needs its `import_ref`.
//! `resolve_src` is what both `get_source` (MCP) and `GET /api/sources/{id}` (UI) use.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::AssertSqlSafe;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::ids::{is_src_id, new_src_id};
use crate::issuer::{DocIssuer, Reader, document_issuers, src_label_shown};
use crate::pyjson::{py_date, row_to_json};

pub const SRC_KINDS: [&str; 9] = [
    "document_region",
    "fhir_import",
    "apple_health",
    "genome_facts",
    "manual",
    "device",
    "agent_proposal",
    "calculated",
    "dicom",
];

/// Tables whose rows carry src_id, in lookup order for `resolve_src`.
pub const FACT_TABLES: [&str; 20] = [
    "observation",
    "condition",
    "medication_statement",
    "allergy",
    "immunization",
    "procedure",
    "encounter",
    "genome_finding",
    "note",
    "imaging_study",
    "genome_dataset",
    "appointment",
    "supplement_plan",
    "family_member",
    "family_edge",
    "care_directive",
    "cycle_entry",
    "cycle_interval",
    "dose_event",
    "pregnancy_episode",
];

/// The subset of [`FACT_TABLES`] that carry a `supersedes` column.
pub const SUPERSEDABLE_FACT_TABLES: [&str; 18] = [
    "observation",
    "condition",
    "medication_statement",
    "allergy",
    "immunization",
    "procedure",
    "encounter",
    "genome_finding",
    "note",
    "family_member",
    "family_edge",
    "care_directive",
    "cycle_entry",
    "cycle_interval",
    "appointment",
    "supplement_plan",
    "dose_event",
    "pregnancy_episode",
];

/// For each source, the sources of the newest versions of the facts that cite it: access to a corrected
/// value is decided by the value as it is now. A source no fact cites, or whose fact has one version, is
/// its own newest. A note typed with a value shares its source and is no version of it. The number of queries depends on the kinds of facts, never on the number of sources.
pub async fn newest_sources(conn: &mut PgConnection, src_ids: &[&str]) -> Result<HashMap<String, Vec<String>>> {
    let mut newest: HashMap<String, Vec<String>> = HashMap::new();
    if !src_ids.is_empty() {
        let cited: Vec<String> = SUPERSEDABLE_FACT_TABLES
            .iter()
            .filter(|table| **table != "note")
            .map(|table| format!("select '{table}' where exists (select 1 from {table} where src_id = any($1))"))
            .collect();
        let tables: Vec<String> = sqlx::query_scalar(AssertSqlSafe(cited.join(" union all ")))
            .bind(src_ids)
            .fetch_all(&mut *conn)
            .await?;
        for table in tables {
            let sql = format!(
                "with recursive version as ( \
                   select src_id as root, id, src_id from {table} where src_id = any($1) \
                   union select v.root, n.id, n.src_id from {table} n join version v on n.supersedes = v.id) \
                 select distinct v.root, coalesce(v.src_id, v.root) from version v \
                 where not exists (select 1 from {table} n where n.supersedes = v.id)"
            );
            let rows: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql))
                .bind(src_ids)
                .fetch_all(&mut *conn)
                .await?;
            for (root, src) in rows {
                newest.entry(root).or_default().push(src);
            }
        }
    }
    for id in src_ids {
        newest.entry((*id).to_owned()).or_insert_with(|| vec![(*id).to_owned()]);
    }
    Ok(newest)
}

fn system() -> String {
    "system".into()
}

/// A new source. Build it, then `validate()` (the pydantic model validator). Field order matches
/// the Python model, so `serde_json::to_value` equals its `model_dump(mode="json")`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SrcIn {
    pub kind: String,
    #[serde(default)]
    pub profile_id: Option<Uuid>,
    #[serde(default)]
    pub document_id: Option<Uuid>,
    #[serde(default)]
    pub page_no: Option<i32>,
    #[serde(default)]
    pub bbox: Option<[f64; 4]>,
    #[serde(default)]
    pub extraction_run_id: Option<Uuid>,
    #[serde(default)]
    pub candidate_row_id: Option<Uuid>,
    #[serde(default)]
    pub import_ref: Option<String>,
    /// The exact bundle key assigned at import. Older sources only have `import_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fhir_bundle_key: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// The lab a person named for a value typed by hand (migration 1818).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lab: Option<String>,
    /// user | token | system
    #[serde(default = "system")]
    pub actor_kind: String,
    #[serde(default)]
    pub actor_id: Option<Uuid>,
    /// An explicit id (fixtures); otherwise generated.
    #[serde(default)]
    pub id: Option<String>,
}

impl SrcIn {
    pub fn new(kind: &str) -> SrcIn {
        SrcIn {
            kind: kind.into(),
            profile_id: None,
            document_id: None,
            page_no: None,
            bbox: None,
            extraction_run_id: None,
            candidate_row_id: None,
            import_ref: None,
            fhir_bundle_key: None,
            label: None,
            lab: None,
            actor_kind: system(),
            actor_id: None,
            id: None,
        }
    }

    /// A person typed it.
    pub fn manual(user_id: Option<Uuid>) -> SrcIn {
        SrcIn {
            actor_kind: "user".into(),
            actor_id: user_id,
            ..SrcIn::new("manual")
        }
    }

    /// The checks of the pydantic model validator.
    pub fn validate(self) -> Result<SrcIn> {
        if !SRC_KINDS.contains(&self.kind.as_str()) {
            return Err(Error::Invalid(format!("unknown src kind {}", self.kind)));
        }
        if !["user", "token", "system"].contains(&self.actor_kind.as_str()) {
            return Err(Error::Invalid(format!("unknown actor_kind {}", self.actor_kind)));
        }
        if self.kind == "document_region"
            && (self.document_id.is_none()
                || self.page_no.is_none()
                || (self.bbox.is_none() && !self.import_ref.as_deref().is_some_and(|r| r.starts_with("archive:"))))
        {
            return Err(Error::Provenance(
                "a document_region source needs document_id, page_no and bbox".into(),
            ));
        }
        if ["fhir_import", "apple_health", "genome_facts"].contains(&self.kind.as_str())
            && self.import_ref.as_deref().is_none_or(str::is_empty)
        {
            return Err(Error::Provenance(format!("a {} source needs import_ref", self.kind)));
        }
        if let Some(id) = &self.id
            && !is_src_id(id)
        {
            return Err(Error::Provenance(format!("bad src id {id:?}")));
        }
        Ok(self)
    }
}

/// What a fact cites: an existing src id, or a new source to create.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // built once per fact, never stored in bulk
pub enum SrcRef {
    Id(String),
    New(SrcIn),
}

impl From<SrcIn> for SrcRef {
    fn from(s: SrcIn) -> Self {
        SrcRef::New(s)
    }
}

impl From<&str> for SrcRef {
    fn from(s: &str) -> Self {
        SrcRef::Id(s.into())
    }
}

impl From<String> for SrcRef {
    fn from(s: String) -> Self {
        SrcRef::Id(s)
    }
}

pub async fn create_src(conn: &mut PgConnection, src: &SrcIn) -> Result<String> {
    let src = src.clone().validate()?;
    let sid = src.id.clone().unwrap_or_else(new_src_id);
    let bbox: Option<Vec<f32>> = src.bbox.map(|b| b.iter().map(|v| *v as f32).collect());
    // Writers without bundle provenance also seed databases at their historical schema versions.
    // A hand entry's lab is written only when there is one, for the same reason.
    let statement = match (src.fhir_bundle_key.is_some(), src.lab.is_some()) {
        (true, false) => {
            "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id, candidate_row_id, \
             import_ref, label, actor_kind, actor_id, fhir_bundle_key) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"
        }
        (false, true) => {
            "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id, candidate_row_id, \
             import_ref, label, actor_kind, actor_id, lab) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"
        }
        (true, true) => {
            "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id, candidate_row_id, \
             import_ref, label, actor_kind, actor_id, fhir_bundle_key, lab) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"
        }
        (false, false) => {
            "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id, candidate_row_id, \
             import_ref, label, actor_kind, actor_id) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)"
        }
    };
    let mut query = sqlx::query(statement)
        .bind(&sid)
        .bind(src.profile_id)
        .bind(&src.kind)
        .bind(src.document_id)
        .bind(src.page_no)
        .bind(bbox)
        .bind(src.extraction_run_id)
        .bind(src.candidate_row_id)
        .bind(&src.import_ref)
        .bind(&src.label)
        .bind(&src.actor_kind)
        .bind(src.actor_id);
    if let Some(key) = &src.fhir_bundle_key {
        query = query.bind(key);
    }
    if let Some(lab) = &src.lab {
        query = query.bind(lab);
    }
    query.execute(conn).await?;
    Ok(sid)
}

/// Insert a batch of validated sources against the current schema, in input order.
pub(crate) async fn create_sources(conn: &mut PgConnection, sources: Vec<SrcIn>) -> Result<Vec<String>> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let sources = sources
        .into_iter()
        .map(|source| {
            let mut source = source.validate()?;
            let id = source.id.get_or_insert_with(new_src_id).clone();
            Ok((id, source))
        })
        .collect::<Result<Vec<_>>>()?;
    let (ids, sources): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id,
           candidate_row_id, import_ref, label, actor_kind, actor_id, fhir_bundle_key)
         select id, profile_id, kind, document_id, page_no, bbox, extraction_run_id,
           candidate_row_id, import_ref, label, actor_kind, actor_id, fhir_bundle_key
         from jsonb_to_recordset($1) as s(id text, profile_id uuid, kind text, document_id uuid, page_no int,
           bbox real[], extraction_run_id uuid, candidate_row_id uuid, import_ref text, label text,
           actor_kind text, actor_id uuid, fhir_bundle_key text)",
    )
    .bind(sqlx::types::Json(sources))
    .execute(conn)
    .await?;
    Ok(ids)
}

/// Accept an existing src id or create one from a `SrcIn`.
///
/// With `profile_id` (the citing fact's profile), an existing src scoped to another profile is
/// refused, so a fact never cites, and `resolve_src` never lists it under, someone else's source.
pub async fn ensure_src(conn: &mut PgConnection, src: &SrcRef, profile_id: Option<Uuid>) -> Result<String> {
    match src {
        SrcRef::Id(id) => {
            let row: Option<(Option<Uuid>,)> = sqlx::query_as("select profile_id from src where id = $1")
                .bind(id)
                .fetch_optional(conn)
                .await?;
            let Some((owner,)) = row else {
                return Err(Error::Provenance(format!("unknown src {id}")));
            };
            if let (Some(want), Some(owner)) = (profile_id, owner)
                && want != owner
            {
                return Err(Error::Provenance(format!("src {id} belongs to another profile")));
            }
            Ok(id.clone())
        }
        SrcRef::New(new) => {
            if let (Some(want), Some(own)) = (profile_id, new.profile_id)
                && want != own
            {
                return Err(Error::Provenance(
                    "a new src belongs to the profile of the fact that cites it".into(),
                ));
            }
            create_src(conn, new).await
        }
    }
}

/// The provenance text of a document value: `"LabNorte · 2026-09-14 · p1"`.
pub async fn region_label(
    conn: &mut PgConnection,
    document_id: Uuid,
    page_no: i32,
    effective_at: Option<&DateTime<FixedOffset>>,
) -> Result<String> {
    let provider: Option<Option<String>> = sqlx::query_scalar("select provider_name from document where id = $1")
        .bind(document_id)
        .fetch_optional(conn)
        .await?;
    Ok(region_label_text(provider.flatten().as_deref(), page_no, effective_at))
}

pub(crate) fn region_label_text(
    provider: Option<&str>,
    page_no: i32,
    effective_at: Option<&DateTime<FixedOffset>>,
) -> String {
    let mut parts = vec![
        provider
            .filter(|p| !p.is_empty())
            .unwrap_or(crate::issuer::NO_ISSUER)
            .to_owned(),
    ];
    if let Some(at) = effective_at {
        parts.push(py_date(&at.date_naive()));
    }
    parts.push(format!("p{page_no}"));
    parts.join(" · ")
}

pub async fn get_src(conn: &mut PgConnection, src_id: &str) -> Result<Option<Map<String, Value>>> {
    let row = sqlx::query("select * from src where id = $1")
        .bind(src_id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(row_to_json).transpose()
}

/// The src row, its document summary, and the facts that cite it with their lifecycle.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSrc {
    pub src: Map<String, Value>,
    pub profile_id: Option<Uuid>,
    /// `{table, id, profile_id, status, status_reason}` for every citing row.
    pub facts: Vec<Map<String, Value>>,
    pub document: Option<Map<String, Value>>,
    /// The issuer of `document` and the scope it needs ([`crate::issuer`]).
    pub issuer: Option<DocIssuer>,
}

impl ResolvedSrc {
    /// Leave out the issuer `reader` may not see: the document's provider name and the issuer
    /// part of the source label ([`crate::issuer::src_label_shown`]).
    pub fn hide_issuer(&mut self, reader: &impl Reader) {
        let issuer = self.issuer.as_ref();
        if let Some(doc) = self.document.as_mut()
            && issuer.is_none_or(|i| i.raw().is_some() && i.shown(reader).is_none())
        {
            doc.insert("provider_name".into(), Value::Null);
        }
        let kind = self.src.get("kind").and_then(Value::as_str).unwrap_or_default();
        if let Some(Value::String(label)) = self.src.get("label") {
            let shown = src_label_shown(issuer, reader, kind, label).into_owned();
            self.src.insert("label".into(), Value::String(shown));
        }
    }
}

fn uuid_of(v: Option<&Value>) -> Option<Uuid> {
    v.and_then(Value::as_str).and_then(|s| Uuid::parse_str(s).ok())
}

/// None for an unknown id. Callers check the profile permission before returning anything, and
/// answer `unknown` for a profile the caller cannot read, so ids leak nothing.
pub async fn resolve_src(conn: &mut PgConnection, src_id: &str) -> Result<Option<ResolvedSrc>> {
    Ok(resolve_sources(conn, &[src_id]).await?.remove(src_id))
}

/// Resolve a set of citation handles, with one lookup per fact table for the whole set.
pub async fn resolve_sources(conn: &mut PgConnection, src_ids: &[&str]) -> Result<HashMap<String, ResolvedSrc>> {
    let ids: Vec<_> = src_ids.iter().copied().filter(|id| is_src_id(id)).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut sources = HashMap::new();
    for row in sqlx::query("select * from src where id = any($1)")
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?
    {
        let id: String = row.try_get("id")?;
        sources.insert(
            id,
            ResolvedSrc {
                src: row_to_json(&row)?,
                profile_id: None,
                facts: Vec::new(),
                document: None,
                issuer: None,
            },
        );
    }
    if sources.is_empty() {
        return Ok(sources);
    }
    let ids: Vec<_> = sources.keys().cloned().collect();
    for table in FACT_TABLES {
        let sql = format!("select id, profile_id, status, status_reason, src_id from {table} where src_id = any($1)");
        for row in sqlx::query(AssertSqlSafe(sql)).bind(&ids).fetch_all(&mut *conn).await? {
            let id: &str = row.try_get("src_id")?;
            if let Some(source) = sources.get_mut(id) {
                let mut fact = Map::new();
                fact.insert("table".into(), Value::String(table.into()));
                fact.extend(row_to_json(&row)?);
                fact.shift_remove("src_id");
                source.facts.push(fact);
            }
        }
    }
    for row in sqlx::query(
        "select c.src_id, c.record_kind as \"table\", c.record_id as id, c.profile_id, c.status, c.status_reason
         from corroborated_fact c join src s on s.id = c.src_id
         where c.src_id = any($1) and s.import_ref like 'archive:%'",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    {
        let id: &str = row.try_get("src_id")?;
        if let Some(source) = sources.get_mut(id) {
            let mut fact = row_to_json(&row)?;
            fact.shift_remove("src_id");
            source.facts.push(fact);
        }
    }
    // A shared relative's source describes the link present when its input was made: a retained
    // revision (all of them history since the cutover), an authored change (superseded once no unit
    // takes its value from it) or a file's publication (superseded once it is no longer eligible).
    // A later relink has its own provenance and is never part of that historical source.
    for row in sqlx::query(
        "select id, profile_id, status, status_reason, src_id from (
         select 1 as priority, m.id, m.profile_id,
                case when m.status = 'current' then 'superseded' else m.status end as status,
                m.status_reason, r.src_id
         from family_ancestor_revision r
         join family_ancestor a on a.id = r.ancestor_id
         join src s on s.id = r.src_id
         join profile p on p.id = s.profile_id and p.household_id = a.household_id
         join family_member m on m.id = r.source_member_id and m.ancestor_id = a.id and m.profile_id = p.id
         where r.src_id = any($1)
         union all
         select 2 as priority, m.id, m.profile_id,
                case when m.status = 'current' and not exists (
                  select 1 from family_authored_change c2
                  where c2.ancestor_id = c.ancestor_id and c2.src_id = c.src_id
                    and c2.seq = (select max(c3.seq) from family_authored_change c3
                                  where c3.ancestor_id = c2.ancestor_id and c3.unit = c2.unit)
                ) then 'superseded' else m.status end,
                m.status_reason, c.src_id
         from (select distinct ancestor_id, src_id, source_member_id from family_authored_change
               where src_id = any($1)) c
         join family_ancestor a on a.id = c.ancestor_id
         join src s on s.id = c.src_id
         join profile p on p.id = s.profile_id and p.household_id = a.household_id
         join family_member m on m.id = c.source_member_id and m.ancestor_id = a.id and m.profile_id = p.id
         union all
         select 3 as priority, m.id, m.profile_id,
                case when m.status = 'current' and not exists (
                  select 1 from family_eligible_publication e where e.id = fp.id
                ) then 'superseded' else m.status end,
                m.status_reason, fp.src_id
         from family_publication fp
         -- the endpoint the publication went through: the link that existed when it was accepted,
         -- in its latest version, never a later relink (#305 review round 4), nor a manual link a
         -- person made over it after the file left (#328 review round 14)
         join lateral (
           select m.id, m.profile_id, m.status, m.status_reason from family_member m
           where m.profile_id = fp.profile_id and m.ancestor_id = fp.ancestor_id
             and m.linked_in <= fp.accepted_in
             and (m.manual_in is null or m.manual_in <= fp.accepted_in)
           order by m.linked_in desc, m.recorded_at desc, m.id desc
           limit 1
         ) m on true
         where fp.src_id = any($1)
         ) family_facts
         order by priority, id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    {
        let id: &str = row.try_get("src_id")?;
        if let Some(source) = sources.get_mut(id) {
            let mut fact = row_to_json(&row)?;
            fact.shift_remove("src_id");
            fact.insert("table".into(), Value::String(crate::family::TABLE.into()));
            // one fact per relative: a first import's endpoint shares its source with its
            // publication, and the publication says whether it still counts (#328 review round 14)
            let same = |f: &Map<String, Value>| f.get("table") == fact.get("table") && f.get("id") == fact.get("id");
            match source.facts.iter_mut().find(|f| same(f)) {
                Some(existing) => *existing = fact,
                None => source.facts.push(fact),
            }
        }
    }
    // A source that corroborates a cycle record (a matching CSV row) describes that record, as the
    // source that wrote it does: its table, id and status.
    // A link whose file was retracted or moved no longer corroborates ([`live_link_sql`]).
    for row in sqlx::query(sqlx::AssertSqlSafe(format!(
        "select coalesce(e.id, i.id) as id, l.profile_id, coalesce(e.status, i.status) as status,
                coalesce(e.status_reason, i.status_reason) as status_reason,
                case when e.id is not null then 'cycle_entry' else 'cycle_interval' end as fact_table, l.src_id
         from cycle_source_link l
         left join cycle_entry e on e.id = l.entry_id and e.profile_id = l.profile_id
         left join cycle_interval i on i.id = l.interval_id and i.profile_id = l.profile_id
         where l.src_id = any($1) and (e.id is not null or i.id is not null) and {live}
         order by l.linked_at, l.id",
        live = crate::cycle_history::live_link_sql("l")
    )))
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    {
        let id: &str = row.try_get("src_id")?;
        let table: String = row.try_get("fact_table")?;
        if let Some(source) = sources.get_mut(id) {
            let mut fact = row_to_json(&row)?;
            fact.shift_remove("src_id");
            fact.shift_remove("fact_table");
            fact.insert("table".into(), Value::String(table));
            source.facts.push(fact);
        }
    }
    let document_ids: HashSet<_> = sources
        .values()
        .filter_map(|s| uuid_of(s.src.get("document_id")))
        .collect();
    let mut documents = HashMap::new();
    let document_ids: Vec<Uuid> = document_ids.into_iter().collect();
    if !document_ids.is_empty() {
        for row in sqlx::query(
            "select id, profile_id, doc_type, mime, pages, provider_name, report_status, collected_at, reported_at, \
             encode(blob_sha256, 'hex') as sha256, status from document where id = any($1)",
        )
        .bind(&document_ids)
        .fetch_all(&mut *conn)
        .await?
        {
            let id: Uuid = row.try_get("id")?;
            documents.insert(id, row_to_json(&row)?);
        }
    }
    let issuers = document_issuers(&mut *conn, &document_ids).await?;
    for source in sources.values_mut() {
        let document_id = uuid_of(source.src.get("document_id"));
        source.issuer = document_id.and_then(|id| issuers.get(&id)).cloned();
        source.document = document_id.and_then(|id| documents.get(&id)).cloned();
        source.profile_id = uuid_of(source.src.get("profile_id"))
            .or_else(|| source.facts.iter().find_map(|f| uuid_of(f.get("profile_id"))))
            .or_else(|| source.document.as_ref().and_then(|d| uuid_of(d.get("profile_id"))));
    }
    Ok(sources)
}
