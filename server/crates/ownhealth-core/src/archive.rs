//! Review archive evidence against immutable versions of existing clinical facts.

use std::io::{Read, Seek};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::dedup::link_observation;
use crate::observations::ObservationIn;
use crate::provenance::{SrcIn, create_src, region_label};
use crate::{Error, Result};

pub const FORMAT: &str = "clinical_archive_jsonl";
pub const MIME: &str = "application/x-ndjson";
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ROWS: usize = 5000;
const SCHEMA: &str = "ownhealth.clinical-archive/v1";

pub fn has_header(head: &[u8]) -> bool {
    let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
    serde_json::from_slice::<Value>(first.trim_ascii())
        .is_ok_and(|header| header.get("schema").and_then(Value::as_str) == Some(SCHEMA))
}

pub(crate) fn valid_archive(mut reader: impl Read + Seek) -> Result<bool> {
    reader.rewind()?;
    let mut bytes = Vec::new();
    reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    Ok(parse(&bytes).is_ok())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Observation,
    Condition,
    MedicationStatement,
    Allergy,
    Immunization,
    Procedure,
    Encounter,
    Appointment,
    SupplementPlan,
}

impl RecordKind {
    pub fn table(self) -> &'static str {
        match self {
            Self::Observation => "observation",
            Self::Condition => "condition",
            Self::MedicationStatement => "medication_statement",
            Self::Allergy => "allergy",
            Self::Immunization => "immunization",
            Self::Procedure => "procedure",
            Self::Encounter => "encounter",
            Self::Appointment => "appointment",
            Self::SupplementPlan => "supplement_plan",
        }
    }

    pub fn scope(self) -> &'static str {
        match self {
            Self::Observation => "read:labs",
            _ => "read:records",
        }
    }

    pub fn label_field(self) -> &'static str {
        match self {
            Self::Observation => "printed_name",
            Self::Condition | Self::Procedure => "text",
            Self::MedicationStatement | Self::SupplementPlan => "name",
            Self::Allergy => "substance",
            Self::Immunization => "vaccine",
            Self::Encounter => "reason_text",
            Self::Appointment => "title",
        }
    }

    pub fn date_field(self) -> &'static str {
        match self {
            Self::Condition => "onset",
            Self::MedicationStatement => "started",
            Self::Immunization => "occurred",
            Self::Procedure => "performed",
            Self::Encounter => "period_start",
            Self::Appointment => "starts_at",
            Self::SupplementPlan => "starts_on",
            _ => "effective_at",
        }
    }

    pub fn detail_field(self) -> &'static str {
        match self {
            Self::Observation => "printed_ref_range",
            Self::Condition => "clinical_status",
            Self::MedicationStatement => "dose_text",
            Self::Allergy => "reaction_text",
            Self::Immunization => "lot",
            Self::Procedure => "code",
            Self::Encounter => "class",
            Self::Appointment => "location",
            Self::SupplementPlan => "decision",
        }
    }

    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Observation => &[],
            Self::Condition => &[
                "text",
                "code",
                "code_system",
                "onset",
                "abatement",
                "clinical_status",
                "verification_status",
            ],
            Self::MedicationStatement => &[
                "name",
                "kind",
                "started",
                "stopped",
                "ingredient",
                "strength",
                "dose_text",
                "med_status",
                "code",
                "code_system",
            ],
            Self::Allergy => &[
                "substance",
                "code",
                "code_system",
                "reaction_text",
                "criticality",
                "clinical_status",
            ],
            Self::Immunization => &["vaccine", "code", "code_system", "occurred", "dose_number", "lot"],
            Self::Procedure => &["text", "code", "code_system", "performed"],
            Self::Encounter => &["reason_text", "class", "provider_name", "period_start", "period_end"],
            Self::Appointment => &[
                "title",
                "starts_at",
                "ends_at",
                "appointment_status",
                "provider",
                "location",
            ],
            Self::SupplementPlan => &["name", "decision", "starts_on", "ends_on", "dose_text", "schedule_text"],
        }
    }
}

pub const RECORD_KINDS: &[RecordKind] = &[
    RecordKind::Observation,
    RecordKind::Condition,
    RecordKind::MedicationStatement,
    RecordKind::Allergy,
    RecordKind::Immunization,
    RecordKind::Procedure,
    RecordKind::Encounter,
    RecordKind::Appointment,
    RecordKind::SupplementPlan,
];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Locator {
    pub sha256: String,
    pub page: i32,
    pub bbox: Option<[f64; 4]>,
}

impl Locator {
    fn valid(&self) -> bool {
        self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && self.page > 0
            && self.bbox.is_none_or(|[x1, y1, x2, y2]| {
                [x1, y1, x2, y2].iter().all(|x| x.is_finite() && *x >= 0.0) && x1 < x2 && y1 < y2
            })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lab {
    pub alias_group: String,
    pub date: NaiveDate,
    pub at: Option<DateTime<FixedOffset>>,
    pub name: String,
    pub value: String,
    pub unit: Option<String>,
    pub comparator: Option<String>,
    pub range: Option<String>,
    pub flag: Option<String>,
    pub specimen: Option<String>,
    pub method: Option<String>,
    #[serde(default, with = "crate::pyjson::opt_decimal")]
    pub numeric_value: Option<Decimal>,
}

impl Lab {
    fn valid(&self) -> bool {
        [&self.alias_group, &self.name, &self.value]
            .iter()
            .all(|s| !s.trim().is_empty())
            && self.at.is_none_or(|at| at.date_naive() == self.date)
            && self
                .comparator
                .as_deref()
                .is_none_or(|cmp| ["<", "<=", ">", ">="].contains(&cmp))
    }

    pub fn from_pdf(obs: &ObservationIn, time_known: bool) -> Self {
        Self {
            alias_group: obs.alias_group.clone(),
            date: obs.effective_at.date_naive(),
            at: time_known.then_some(obs.effective_at),
            name: obs.printed_name.clone(),
            value: obs.printed_value.clone(),
            unit: obs.unit_ucum.clone().or_else(|| obs.printed_unit.clone()),
            comparator: obs.value_cmp.clone(),
            range: obs.printed_ref_range.clone(),
            flag: obs.printed_flag.clone(),
            specimen: obs.specimen.clone(),
            method: obs.method.clone(),
            numeric_value: obs.value_num,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Row {
    pub source: Locator,
    pub kind: RecordKind,
    pub lab: Option<Lab>,
    pub fields: Option<Map<String, Value>>,
    pub record_id: Option<Uuid>,
}

impl Row {
    fn valid(&self) -> bool {
        self.source.valid()
            && match self.kind {
                RecordKind::Observation => self.fields.is_none() && self.lab.as_ref().is_some_and(Lab::valid),
                kind => {
                    self.lab.is_none()
                        && self.fields.as_ref().is_some_and(|f| {
                            f.get(kind.label_field())
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty())
                                && f.keys().all(|k| kind.fields().contains(&k.as_str()))
                                && (!matches!(kind, RecordKind::MedicationStatement)
                                    || matches!(
                                        f.get("kind").and_then(Value::as_str),
                                        Some("medication" | "supplement")
                                    ))
                        })
                }
            }
    }
}

/// Preserve the input as a document blob. Invalid lines stay in place and get a skip result.
pub fn parse(bytes: &[u8]) -> Result<Vec<(usize, Option<Row>)>> {
    let input = std::str::from_utf8(bytes).ok();
    if bytes.len() > MAX_BYTES || input.is_none() || !has_header(bytes) {
        return Err(Error::Upload(
            "Use UTF-8 JSONL with an ownhealth.clinical-archive/v1 header, up to 8 MiB.".into(),
        ));
    }
    let rows: Vec<_> = input
        .unwrap_or_default()
        .lines()
        .enumerate()
        .skip(1)
        .filter(|(_, line)| !line.trim().is_empty())
        .take(MAX_ROWS + 1)
        .map(|(index, line)| (index + 1, serde_json::from_str::<Row>(line).ok().filter(Row::valid)))
        .collect();
    if rows.len() > MAX_ROWS || rows.is_empty() {
        return Err(Error::Upload(
            "An archive sidecar needs 1 to 5000 rows after the header.".into(),
        ));
    }
    Ok(rows)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Exact,
    Linked,
    Ambiguous,
    Conflict,
    Unmatched,
    Identity,
    SourceUnavailable,
    Skipped,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Fact {
    pub id: Uuid,
    pub label: Option<String>,
    pub value: Option<String>,
    pub unit: Option<String>,
    pub date: Option<String>,
    pub detail: Option<String>,
    #[sqlx(default)]
    pub exact: bool,
    #[serde(skip)]
    fields: Value,
}

#[derive(Debug)]
pub struct Match {
    pub outcome: Outcome,
    pub matches: Vec<Fact>,
}

fn fold(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn same_field(submitted: &Value, saved: &Value) -> bool {
    match (submitted.as_str(), saved.as_str()) {
        (Some(a), Some(b)) => {
            fold(a) == fold(b)
                || DateTime::parse_from_rfc3339(a)
                    .ok()
                    .zip(DateTime::parse_from_rfc3339(b).ok())
                    .is_some_and(|(a, b)| a == b)
        }
        _ => submitted == saved,
    }
}

fn number(text: &str) -> Option<Decimal> {
    // A lone comma is the decimal separator in the staged Spanish values. Grouped numbers
    // need the existing PDF normalizer or an ungrouped sidecar value.
    text.trim()
        .trim_start_matches(['<', '>', '='])
        .trim()
        .replace(',', ".")
        .parse()
        .ok()
}

fn lab_match(lab: &Lab, saved: &Value) -> (bool, bool) {
    let field = |key: &str| saved[key].as_str();
    let cmp = field("value_cmp");
    let value = field("printed_value").unwrap_or_default();
    let units = [field("unit_ucum"), field("printed_unit")];
    let same_value = match (
        lab.numeric_value.or_else(|| number(&lab.value)),
        saved["value_num"]
            .as_number()
            .and_then(|n| n.to_string().parse::<Decimal>().ok()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => fold(&lab.value) == fold(value),
    };
    let optional_same = |value: Option<&str>, stored: Option<&str>| {
        value
            .zip(stored)
            .is_none_or(|(value, stored)| fold(value) == fold(stored))
    };
    let printed_at = field("effective_at").and_then(|at| DateTime::parse_from_rfc3339(at).ok());
    let saved_date_only = field("effective_precision") == Some("date")
        || (field("effective_precision") == Some("unspecified")
            && printed_at.is_some_and(|at| at.time() == chrono::NaiveTime::MIN));
    let same_time = lab
        .at
        .map_or(saved_date_only, |at| !saved_date_only && printed_at == Some(at));
    let compatible_time = same_time || lab.at.is_none() || saved_date_only;
    let same_reading = same_value
        && lab.comparator.as_deref() == cmp
        && units.into_iter().any(|unit| match (lab.unit.as_deref(), unit) {
            (Some(a), Some(b)) => a.trim() == b.trim(),
            (None, None) => units.iter().all(Option::is_none),
            _ => false,
        })
        && optional_same(lab.range.as_deref(), field("printed_ref_range"))
        && optional_same(lab.flag.as_deref(), field("printed_flag"))
        && optional_same(lab.specimen.as_deref(), field("specimen"))
        && optional_same(lab.method.as_deref(), field("method"));
    (same_reading && compatible_time, same_time)
}

pub async fn compare(
    conn: &mut PgConnection,
    perm: &Permission,
    kind: RecordKind,
    lab: Option<&Lab>,
    fields: Option<&Map<String, Value>>,
    record_id: Option<Uuid>,
) -> Result<Match> {
    if !perm.has(kind.scope()) {
        return Ok(Match {
            outcome: Outcome::Skipped,
            matches: Vec::new(),
        });
    }
    let match_filter = if lab.is_some() {
        "f.category = 'laboratory' and f.alias_group = $4
         and coalesce(f.effective_date, (f.effective_at at time zone 'UTC')::date) = $5"
    } else {
        "($2::uuid is not null or lower(regexp_replace(btrim(to_jsonb(f)->>($4::text)), '\\s+', ' ', 'g')) = $5::text)"
    };
    let sql = format!(
        "select f.id, to_jsonb(f)->>'{label}' as label, to_jsonb(f)->>'printed_value' as value,
         to_jsonb(f)->>'printed_unit' as unit, coalesce(to_jsonb(f)->>'effective_date', to_jsonb(f)->>'{date}') as date,
         to_jsonb(f)->>'{detail}' as detail, to_jsonb(f) as fields from {table} f
         where f.profile_id = $1 and ($2::uuid is null or f.id = $2) and f.status in ('current', 'provisional')
         and ($3 or cardinality(f.sensitivity) = 0) and {match_filter}
         order by f.id",
        label = kind.label_field(),
        date = kind.date_field(),
        detail = kind.detail_field(),
        table = kind.table(),
    );
    let query = sqlx::query_as::<_, Fact>(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(record_id)
        .bind(perm.may_read_sensitive(kind.scope()));
    let mut matches = match lab {
        Some(lab) => query.bind(&lab.alias_group).bind(lab.date).fetch_all(conn).await?,
        None => {
            query
                .bind(kind.label_field())
                .bind(
                    fields
                        .and_then(|f| f.get(kind.label_field()))
                        .and_then(Value::as_str)
                        .map(fold),
                )
                .fetch_all(conn)
                .await?
        }
    };
    let mut exact_count = 0;
    for fact in &mut matches {
        let (compatible, same_time) = match lab {
            Some(lab) => lab_match(lab, &fact.fields),
            None => (
                fields.is_some_and(|fields| fields.iter().all(|(key, value)| same_field(value, &fact.fields[key]))),
                true,
            ),
        };
        fact.exact = compatible;
        exact_count += usize::from(compatible && same_time);
    }
    let count = matches.iter().filter(|f| f.exact).count();
    let strong_key = lab.is_some()
        || record_id.is_some()
        || fields.is_some_and(|fields| {
            fields
                .iter()
                .any(|(key, value)| key != kind.label_field() && key != "kind" && !value.is_null())
        });
    let (outcome, matches) = match (matches.len(), count) {
        (0, _) => (Outcome::Unmatched, matches),
        (1, 1) if strong_key && exact_count == 1 => (Outcome::Exact, matches),
        (_, 0) => (Outcome::Conflict, matches),
        _ => (Outcome::Ambiguous, matches),
    };
    Ok(Match { outcome, matches })
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Page {
    pub id: Uuid,
    pub identity_match: Option<String>,
    width_pt: f32,
    height_pt: f32,
}

pub async fn resolve_page(conn: &mut PgConnection, perm: &Permission, source: &Locator) -> Result<Option<Page>> {
    let page = sqlx::query_as::<_, Page>(
        "select d.id, d.identity_match, p.width_pt, p.height_pt from document d
         join document_page p on p.document_id = d.id and p.page_no = $3
         where d.profile_id = $1 and d.blob_sha256 = decode($2, 'hex') and d.status = 'active'
         and d.identity_match is distinct from 'mismatch'",
    )
    .bind(perm.profile.id)
    .bind(&source.sha256)
    .bind(source.page)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(page) = page
        && source
            .bbox
            .is_none_or(|[_, _, x2, y2]| x2 <= f64::from(page.width_pt) && y2 <= f64::from(page.height_pt))
        && crate::documents::file_opens(conn, perm, page.id).await?
    {
        return Ok(Some(page));
    }
    Ok(None)
}

pub async fn already_linked(
    conn: &mut PgConnection,
    kind: RecordKind,
    target: Uuid,
    id: Uuid,
    page: i32,
) -> Result<bool> {
    let sql = format!(
        "select exists (select 1 from src s where s.document_id = $1 and s.page_no = $2
           and (exists (select 1 from {table} f where f.id = $3 and f.src_id = s.id)
                or exists (select 1 from corroborated_fact c where c.src_id = s.id
                  and c.record_kind = $4 and c.record_id = $3)))",
        table = kind.table(),
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(page)
        .bind(target)
        .bind(kind.table())
        .fetch_one(conn)
        .await?)
}

pub async fn lock_profile(conn: &mut PgConnection, profile: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ownhealth.archive:' || $1::uuid::text, 0))")
        .bind(profile)
        .execute(conn)
        .await?;
    Ok(())
}

async fn lock_target(conn: &mut PgConnection, kind: RecordKind, profile: Uuid, target: Uuid) -> Result<bool> {
    let sql = format!(
        "select cardinality(sensitivity) > 0 from {}
         where profile_id = $1 and id = $2 and status in ('current', 'provisional') for share",
        kind.table(),
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(profile)
        .bind(target)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| Error::Review("The saved record changed. Refresh the preview.".into()))
}

pub async fn link(conn: &mut PgConnection, kind: RecordKind, target: Uuid, source: SrcIn) -> Result<()> {
    let id = source
        .document_id
        .ok_or_else(|| Error::Review("Source document is unavailable.".into()))?;
    let page = source
        .page_no
        .ok_or_else(|| Error::Review("Source page is unavailable.".into()))?;
    let profile = source
        .profile_id
        .ok_or_else(|| Error::Review("Source profile is unavailable.".into()))?;
    if lock_target(conn, kind, profile, target).await? {
        // The page can still hold sensitive material after the corroborated fact is revised.
        sqlx::query(
            "update document set flags = flags || '{\"sensitive\":true}'::jsonb where id = $1 and profile_id = $2",
        )
        .bind(id)
        .bind(profile)
        .execute(&mut *conn)
        .await?;
    }
    if already_linked(conn, kind, target, id, page).await? {
        return Ok(());
    }
    let src_id = create_src(conn, &source).await?;
    if matches!(kind, RecordKind::Observation) {
        link_observation(conn, target, &src_id, Some(id)).await?;
    } else {
        sqlx::query(
            "insert into archive_record_source (src_id, profile_id, record_kind, record_id) values ($1,$2,$3,$4)",
        )
        .bind(src_id)
        .bind(profile)
        .bind(kind.table())
        .bind(target)
        .execute(conn)
        .await?;
    }
    Ok(())
}

pub async fn manifest_citation(
    conn: &mut PgConnection,
    profile_id: Uuid,
    actor_id: Uuid,
    document_id: Uuid,
    locator: &Locator,
    manifest_sha: &str,
    line: usize,
) -> Result<SrcIn> {
    Ok(SrcIn {
        profile_id: Some(profile_id),
        document_id: Some(document_id),
        page_no: Some(locator.page),
        bbox: locator.bbox,
        label: Some(region_label(conn, document_id, locator.page, None).await?),
        import_ref: Some(format!("archive:{manifest_sha}#L{line}")),
        actor_id: Some(actor_id),
        actor_kind: "user".into(),
        ..SrcIn::new("document_region")
    })
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct AcceptedFact {
    pub id: Uuid,
    pub kind: String,
    pub label: Option<String>,
    pub value: Option<String>,
    pub unit: Option<String>,
    pub src_id: String,
    pub page: Option<i32>,
}

/// Only current accepted facts of the document's current owner. The caller checks file access.
pub async fn accepted_facts(conn: &mut PgConnection, perm: &Permission, document: Uuid) -> Result<Vec<AcceptedFact>> {
    let mut facts = Vec::new();
    for kind in RECORD_KINDS.iter().copied().filter(|k| perm.has(k.scope())) {
        let is_observation = matches!(kind, RecordKind::Observation);
        let sql = format!(
            "select f.id, $3::text as kind, to_jsonb(f)->>'{label}' as label, to_jsonb(f)->>'printed_value' as value,
            to_jsonb(f)->>'printed_unit' as unit, s.id as src_id, s.page_no as page
            from {table} f join src s on s.id = f.src_id
            where s.document_id = $1 and s.profile_id = $2 and f.profile_id = $2 and f.status in ('current', 'provisional')
            and ($4 or cardinality(f.sensitivity) = 0) {lab}
            union all
            select c.record_id, c.record_kind, c.fields->>'{label}', c.fields->>'printed_value', c.fields->>'printed_unit', s.id, s.page_no
            from src s join corroborated_fact c on c.src_id = s.id
            where s.document_id = $1 and s.profile_id = $2 and c.profile_id = $2 and c.record_kind = $3
            and c.status in ('current', 'provisional') and ($4 or cardinality(c.sensitivity) = 0) {linked_lab}
            order by page nulls last, label, src_id",
            table = kind.table(), label = kind.label_field(),
            lab = if is_observation { "and f.category = 'laboratory'" } else { "" },
            linked_lab = if is_observation { "and c.category = 'laboratory'" } else { "" },
        );
        let rows = sqlx::query_as::<_, AcceptedFact>(AssertSqlSafe(sql))
            .bind(document)
            .bind(perm.profile.id)
            .bind(kind.table())
            .bind(perm.may_read_sensitive(kind.scope()))
            .fetch_all(&mut *conn)
            .await?;
        if !rows.is_empty() {
            perm.record_read(&[kind.scope()]);
        }
        facts.extend(rows);
    }
    Ok(facts)
}

#[derive(sqlx::FromRow)]
pub struct Corroboration {
    pub src_id: String,
    pub record_id: Uuid,
    pub profile_id: Uuid,
    pub document_id: Option<Uuid>,
    pub category: Option<String>,
    pub sensitivity: Vec<String>,
}

pub async fn visible_corroborations(
    conn: &mut PgConnection,
    perm: &Permission,
    record_ids: &[Uuid],
    at: Option<DateTime<Utc>>,
) -> Result<std::collections::HashMap<Uuid, Vec<String>>> {
    let rows = sqlx::query_as::<_, Corroboration>(
        "select c.src_id, c.record_id, c.profile_id, s.document_id, c.category, c.sensitivity
         from corroborated_fact c join src s on s.id = c.src_id
         join document d on d.id = s.document_id and d.profile_id = c.profile_id and d.status = 'active'
         where c.profile_id = $1 and s.profile_id = $1 and c.record_id = any($2) and ($3::timestamptz is null or s.created_at <= $3)
         order by c.record_id, s.created_at, c.src_id",
    ).bind(perm.profile.id).bind(record_ids).bind(at).fetch_all(&mut *conn).await?;
    let docs: Vec<_> = rows.iter().filter_map(|r| r.document_id).collect();
    let open = crate::documents::files_open(conn, perm, &docs).await?;
    let mut out: std::collections::HashMap<Uuid, Vec<String>> = std::collections::HashMap::new();
    for row in rows {
        let scope = row
            .category
            .as_deref()
            .map_or("read:records", crate::observations::category_scope);
        if perm.has(scope)
            && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
            && row.document_id.is_some_and(|id| open.contains(&id))
        {
            let sources = out.entry(row.record_id).or_default();
            if sources.len() < 50 {
                sources.push(row.src_id);
            }
        }
    }
    Ok(out)
}
