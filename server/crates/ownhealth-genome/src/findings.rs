//! Reading genome findings: gating, coverage first, evidence filter, PGx for one drug
//! (genomics.md 3, 6, 7; `genome/findings.py`).
//!
//! Gating happens here, in the server, never in a prompt:
//! - sensitive findings (APOE e4, SF cancer and cardiac genes, producer-tagged sensitive or adult-onset)
//!   need `gate.sensitive`; otherwise they are counted in `withheld_sensitive` and not described;
//! - for a minor, sensitive, adult-onset, carrier and PRS findings are left out, whatever the switches say.
//!   `withheld_minor` is 1 for every minor, and the answer is the same with a hidden finding and without one.
//!
//! Three readings protect the person from a number that no longer holds (v0.3): a PGx call made
//! against an older CPIC change log or PharmCAT minor carries `stale` with the OwnGenome steps to
//! re-run; a PRS outside its validated coverage or ancestry loses its percentile (`prs` says why);
//! a rare P/LP typed on a chip carries `chip_note` with the PPV figure and its source.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use ownhealth_core::access::{Permission, get_profile, majority};
use ownhealth_core::lifecycle::visible_sql;
use ownhealth_core::pyjson::{f32_json, py_isoformat_utc};
use ownhealth_core::{Error, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::carrier::{FileFacts, has_unknown_phase};
use crate::clinvar::PLP_CATEGORIES;
use crate::forms::is_pgs_id;
use crate::is_unread;
use crate::pgx_result::{self, PgxResult, any_differ};
use crate::schema::{CHIP_ASSAYS, UNCONFIRMED_ON_CHIP, py_str};
use crate::sensitive::{is_carrier_gene, is_sensitive_gene};
use crate::withdrawal::{self, not_withdrawn_sql, withdrawn_sql};
use crate::{CATEGORIES, CONFIDENCE, EVIDENCE, Gate};

const CPIC_SNAPSHOT: &str = include_str!("../../../../data/rules/cpic/snapshot.json");
const PGX_RELEASES: &str = include_str!("../../../../data/genome/pgx_releases.json");

/// Positive predictive value of a very rare P/LP call on a genotyping array in UK Biobank (about 16%),
/// Weedon et al. 2021, BMJ (PMID 33589468).
pub const CHIP_PPV_PCT: i64 = 16;
pub const CHIP_PPV_CITE: &str = "https://pubmed.ncbi.nlm.nih.gov/33589468/";
/// genomics.md 12: no percentile for a PRS that matched fewer of its variants than this.
pub const PRS_MIN_MATCHED_PCT: f64 = 75.0;
/// The longest text of the file a refused PRS keeps: the name of its condition, its trait or its reference panel.
const PRS_TEXT_CHARS: usize = 200;
/// What a file writes in `most_similar_pop` when no group was assigned, if it writes anything. It names no population.
const PRS_UNKNOWN_POP: &str = "reference";

#[allow(clippy::expect_used)]
static NORMAL_PHENOTYPE: LazyLock<Regex> = LazyLock::new(|| {
    // The pattern is a source literal.
    Regex::new(r"(?i)^(normal|normal metabolizer|normal function|typical|extensive)").expect("a constant regex")
});

/// The gate for one caller on one profile. `surface` is "ui" (the profile's UI switch; "api" too) or
/// "agents" (the agents switch; "mcp" too, mcp.md 9.7). Both need the genome and sensitive scopes
/// from the same permission source.
pub fn gate_for(perm: &Permission, surface: &str, on: NaiveDate, age_of_majority: i32) -> Result<Gate> {
    let p = &perm.profile;
    let (surface, switch) = match surface {
        "ui" | "api" => ("ui", p.genome_sensitive_ui),
        "agents" | "mcp" => ("agents", p.genome_sensitive_agents),
        other => return Err(Error::Invalid(format!("unknown surface '{other}'"))),
    };
    Ok(Gate {
        surface: surface.into(),
        genome: perm.has("read:genome"),
        raw: perm.has("read:genome_raw"),
        sensitive: perm.opens_sensitive_genome(switch),
        minor: p.is_minor_now_or_on(on, age_of_majority),
        at_pgx_site: false,
    })
}

/// End of the as_of day (UTC) for the lifecycle predicate.
pub fn as_of_bound(as_of: Option<NaiveDate>) -> Option<DateTime<Utc>> {
    as_of.map(|d| (d + Duration::days(1)).and_time(NaiveTime::MIN).and_utc() - Duration::microseconds(1))
}

/// One `genome_finding` row with its dataset's columns (`visible_rows`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FindingRow {
    pub id: Uuid,
    pub dataset_id: Uuid,
    pub fact_id: String,
    pub category: String,
    pub gene: Option<String>,
    pub rsid: Option<String>,
    pub hgvs: Option<String>,
    pub diplotype: Option<String>,
    pub phenotype: Option<String>,
    pub activity_score: Option<f64>,
    pub zygosity: Option<String>,
    pub evidence: String,
    pub confidence: String,
    pub call_state: Option<String>,
    pub verification_status: String,
    pub sensitive: bool,
    pub adult_onset: bool,
    pub carrier: bool,
    pub status: String,
    pub src_id: String,
    pub fact: Json<Value>,
    pub assay: String,
    pub owngenome_version: String,
    pub db_versions: Json<Value>,
    pub sample_id: String,
    pub imported_at: DateTime<Utc>,
    pub subject: Json<Value>,
    pub qc: Json<Value>,
    /// Set by the read: it rests on two variants of one gene that may sit on the same copy of it.
    #[sqlx(skip)]
    pub unknown_phase: bool,
    /// Set by the dedupe: how many sources hold this fact id.
    #[sqlx(skip)]
    pub n_sources: usize,
    /// Set by the dedupe: the CPIC version the quoted guidance comes from.
    #[sqlx(skip)]
    pub guidance_cpic_version: Option<String>,
    /// Set by the dedupe: the source that the quoted guidance comes from.
    #[sqlx(skip)]
    pub guidance_src: Option<String>,
}

impl FindingRow {
    fn fact_get(&self, key: &str) -> Option<&Value> {
        self.fact.0.get(key).filter(|v| !v.is_null())
    }

    fn cpic_version(&self) -> String {
        match self.db_versions.0.get("cpic") {
            Some(v) if truthy(v) => py_str(Some(v)),
            _ => String::new(),
        }
    }
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|v| truthy(v))
}

/// 'minor', 'sensitive' or None for one finding row.
pub fn withheld_reason(row: &FindingRow, gate: &Gate) -> Option<&'static str> {
    if gate.minor && (row.sensitive || row.adult_onset || row.carrier) {
        return Some("minor");
    }
    if row.sensitive && !gate.sensitive {
        return Some("sensitive");
    }
    None
}

/// Whether a call that names `gene` gets one fixed answer under `gate`, decided before anything on file is read:
/// the gate may hide a finding because of this gene, and no answer may tell whether there is one. For a child
/// that includes the carrier panel, but not the genes that guide the child's prescriptions.
pub fn gene_is_closed(gene: &str, gate: &Gate) -> bool {
    let g = gene.trim().to_uppercase();
    (is_sensitive_gene(Some(&g)) && (gate.minor || !gate.sensitive))
        || (gate.minor && is_carrier_gene(Some(&g)) && !is_guided_drug_gene(&g))
}

const FINDING_COLUMNS: &str = "select f.id, f.dataset_id, f.fact_id, f.category, f.gene, f.rsid, f.hgvs, \
     f.diplotype, f.phenotype, cast(f.activity_score as float8) as activity_score, f.zygosity, f.evidence, \
     f.confidence, f.call_state, f.verification_status, f.sensitive, f.adult_onset, f.carrier, f.status, f.src_id, \
     f.fact, d.assay, d.owngenome_version, d.db_versions, d.sample_id, d.imported_at, d.subject, d.qc from genome_finding f \
     join genome_dataset d on d.id = f.dataset_id where f.profile_id = $1 and d.status <> 'retracted'";

/// The rows with each gene as HGNC writes it, whatever spelling its file used: `C9ORF72` and `C9orf72` in two
/// files are one gene to every reader. Only these functions read a `FindingRow`, so no reader sees two.
fn one_spelling(mut rows: Vec<FindingRow>) -> Vec<FindingRow> {
    for r in &mut rows {
        r.gene = r.gene.as_deref().map(|g| crate::schema::hgnc_case(&g.to_uppercase()));
    }
    rows
}

/// [`has_unknown_phase`] for a row, by the rows of its own facts file.
fn unknown_phase(r: &FindingRow, rows: &[FindingRow]) -> bool {
    if !PLP_CATEGORIES.contains(&r.category.as_str()) || r.carrier {
        return false;
    }
    let same_file = rows.iter().filter(|o| o.dataset_id == r.dataset_id);
    let file = FileFacts::new(&r.subject.0, &r.qc.0, same_file.map(|o| &o.fact.0).collect());
    has_unknown_phase(&r.fact.0, &file)
}

/// Every finding row of the profile visible at as_of, with its dataset's columns, ungated. A finding
/// the person withdrew (`withdrawal.rs`) is not visible from its withdrawal on.
/// `known_at` is the instant the answer reads the store as of ([`as_of_bound`] for a whole day);
/// None reads the current rows.
pub async fn visible_rows(
    conn: &mut PgConnection,
    profile_id: Uuid,
    known_at: Option<DateTime<Utc>>,
) -> Result<Vec<FindingRow>> {
    let on_file = withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "{FINDING_COLUMNS} and {} and {}",
        visible_sql("f", "$2"),
        not_withdrawn_sql("f", "$2", on_file)
    );
    let mut rows = sqlx::query_as::<_, FindingRow>(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(known_at)
        .fetch_all(conn)
        .await?;
    let unknown: Vec<bool> = rows.iter().map(|r| unknown_phase(r, &rows)).collect();
    for (r, unknown) in rows.iter_mut().zip(unknown) {
        r.unknown_phase = unknown;
    }
    Ok(one_spelling(rows))
}

/// The rows that take part in picking the winner of each finding: those of the current files, without the ones the
/// minor rule keeps back. A child's answer is then the one of a child whose files do not hold them (#561). A row
/// that the sensitive switch hides stays, so it can win and withhold its finding.
fn taking_part(mut rows: Vec<FindingRow>, datasets: &HashSet<Uuid>, gate: &Gate) -> Vec<FindingRow> {
    rows.retain(|r| datasets.contains(&r.dataset_id) && withheld_reason(r, gate) != Some("minor"));
    rows
}

/// The current rows of the profile's finding `fact_id`, withdrawn or not, ungated: what a withdrawal or a
/// restore acts on. A superseded row, or one of a retracted dataset, is not among them.
pub async fn current_rows_of(conn: &mut PgConnection, profile_id: Uuid, fact_id: &str) -> Result<Vec<FindingRow>> {
    let sql = format!("{FINDING_COLUMNS} and {} and f.fact_id = $3", visible_sql("f", "$2"));
    let rows = sqlx::query_as::<_, FindingRow>(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(None::<DateTime<Utc>>)
        .bind(fact_id)
        .fetch_all(conn)
        .await?;
    Ok(one_spelling(rows))
}

/// The current finding rows of the profile that are withdrawn now, ungated: what the Genome page lists
/// apart, with the reason.
pub async fn rows_withdrawn(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<FindingRow>> {
    let on_file = withdrawal::on_file(&mut *conn).await?;
    let sql = format!(
        "{FINDING_COLUMNS} and {} and {}",
        visible_sql("f", "$2"),
        withdrawn_sql("f", "$2", on_file)
    );
    let rows = sqlx::query_as::<_, FindingRow>(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(None::<DateTime<Utc>>)
        .fetch_all(conn)
        .await?;
    Ok(one_spelling(rows))
}

/// The current rows of every finding that has a withdrawal, in force or restored, ungated.
pub(crate) async fn rows_ever_withdrawn(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<FindingRow>> {
    let sql = format!(
        "{FINDING_COLUMNS} and {} and exists (select 1 from genome_finding_withdrawal w \
         where w.profile_id = f.profile_id and w.fact_id = f.fact_id)",
        visible_sql("f", "$2")
    );
    let rows = sqlx::query_as::<_, FindingRow>(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(None::<DateTime<Utc>>)
        .fetch_all(conn)
        .await?;
    Ok(one_spelling(rows))
}

/// One `genome_dataset` row with its raw-file pointers as hex.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DatasetRow {
    pub id: Uuid,
    pub sample_id: String,
    pub assay: String,
    pub build: String,
    pub owngenome_version: String,
    pub db_versions: Json<Value>,
    pub src_id: String,
    pub imported_at: DateTime<Utc>,
    pub assay_detail: Json<Value>,
    pub producer: Json<Value>,
    pub vcf: Option<String>,
    pub tbi: Option<String>,
    pub gvcf: Option<String>,
    pub gvcf_tbi: Option<String>,
    pub sites: Option<String>,
    pub sites_tbi: Option<String>,
    /// The facts file's `files[]`, paths only (see [`crate::ingest::file_locations`]).
    pub files: Json<Value>,
    /// The facts file's optional `inputs[]`: where the run's reads or VCF live.
    pub inputs: Json<Value>,
}

/// The profile's datasets visible at as_of, newest first.
/// The datasets on file, newest first: current ones (or those known at `as_of`), never one whose
/// genome-facts.json document was retracted.
pub async fn current_datasets(
    conn: &mut PgConnection,
    profile_id: Uuid,
    known_at: Option<DateTime<Utc>>,
) -> Result<Vec<DatasetRow>> {
    // A backup check builds each profile's state on the restored dump before any migration runs: a dump
    // from before migration 0303, which adds both lists, reads as listing no files and no inputs.
    let has_lists: bool = sqlx::query_scalar(
        "select exists(select 1 from pg_attribute where attrelid = 'genome_dataset'::regclass \
         and attname = 'files' and not attisdropped)",
    )
    .fetch_one(&mut *conn)
    .await?;
    let lists = if has_lists {
        "files, inputs"
    } else {
        "'[]'::jsonb as files, '[]'::jsonb as inputs"
    };
    let sql = format!(
        "select id, sample_id, assay, build, owngenome_version, db_versions, src_id, imported_at, assay_detail, \
         producer, encode(vcf_blob, 'hex') as vcf, encode(tbi_blob, 'hex') as tbi, encode(gvcf_blob, 'hex') as gvcf, \
         encode(gvcf_tbi_blob, 'hex') as gvcf_tbi, encode(sites_blob, 'hex') as sites, \
         encode(sites_tbi_blob, 'hex') as sites_tbi, {lists} from genome_dataset where profile_id = $1 and \
         not exists (select 1 from document doc where doc.id = genome_dataset.document_id \
         and doc.status = 'retracted') and \
         (case when cast($2 as timestamptz) is null then status = 'current' else imported_at <= \
         cast($2 as timestamptz) and status <> 'retracted' and (superseded_at is null or superseded_at > \
         cast($2 as timestamptz)) end) order by imported_at desc, id"
    );
    Ok(sqlx::query_as::<_, DatasetRow>(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(known_at)
        .fetch_all(conn)
        .await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CoverageRow {
    pub dataset_id: Uuid,
    pub scope: String,
    pub target: String,
    pub panel: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    pub fraction_callable: Option<f32>,
    pub note: Option<String>,
}

pub async fn coverage_rows(conn: &mut PgConnection, dataset_ids: &[Uuid]) -> Result<Vec<CoverageRow>> {
    if dataset_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as::<_, CoverageRow>(
        "select dataset_id, scope, target, panel, state, reason, fraction_callable, note from genome_coverage \
         where dataset_id = any($1) order by panel nulls last, target",
    )
    .bind(dataset_ids)
    .fetch_all(conn)
    .await?)
}

/// `{"trust": "untrusted_text", "origin": "genome_facts", "text": ...}`, or null.
pub fn untrusted_fact_text(text: Option<&Value>) -> Value {
    match text {
        None | Some(Value::Null) => Value::Null,
        Some(t) => json!({"trust": "untrusted_text", "origin": "genome_facts", "text": t}),
    }
}

/// Python's `round(x, 4)`.
fn round4(x: f64) -> f64 {
    format!("{x:.4}").parse().unwrap_or(x)
}

// ---------------------------------------------------------------- stale ----

/// One CPIC change log row that can change a call or its guidance (gene, recommendation or guideline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpicChange {
    pub date: String,
    pub genes: Vec<String>,
}

/// One OwnGenome step that makes a PGx call again: its number, its name and its doc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerunStep {
    pub step: i64,
    pub name: String,
    pub cite: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub released: String,
}

/// What a PGx call is measured against: the CPIC change log (`rules/cpic/snapshot.json`), the latest
/// PharmCAT release and the OwnGenome steps that re-make a call (`genome/pgx_releases.json`). Both are
/// written by `data/rules/cpic/fetch.py`; nothing is fetched at runtime.
#[derive(Debug, Clone, Default)]
pub struct PgxReleases {
    pub cpic_changes: Vec<CpicChange>,
    pub pharmcat: Option<Release>,
    pub rerun_steps: Vec<RerunStep>,
}

static SHIPPED: LazyLock<PgxReleases> = LazyLock::new(|| {
    let snap: Value = serde_json::from_str(CPIC_SNAPSHOT).unwrap_or_default();
    let rel: Value = serde_json::from_str(PGX_RELEASES).unwrap_or_default();
    let rows: &[Value] = rel.get("rows").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    PgxReleases {
        cpic_changes: snap
            .get("change_log")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|c| CpicChange {
                date: str_of(c, "date"),
                genes: c
                    .get("genes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_uppercase)
                    .collect(),
            })
            .collect(),
        pharmcat: rows.iter().find(|r| r["id"] == "pharmcat").map(|r| Release {
            version: str_of(r, "latest"),
            released: str_of(r, "released"),
        }),
        rerun_steps: rows
            .iter()
            .filter_map(|r| {
                Some(RerunStep {
                    step: r.get("step").and_then(Value::as_i64)?,
                    name: str_of(r, "name"),
                    cite: str_of(r, "cite"),
                })
            })
            .collect(),
    }
});

/// `YYYY-MM` or `YYYY-MM-DD`.
fn is_cpic_version(v: &str) -> bool {
    let b = v.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    (b.len() == 7 || b.len() == 10)
        && digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && (b.len() == 7 || (b[7] == b'-' && digits(8..10)))
}

/// `3.4.0` or `v3.4` to (3, 4).
fn major_minor(v: &str) -> Option<(u32, u32)> {
    let mut parts = v.trim().trim_start_matches('v').split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

impl PgxReleases {
    pub fn shipped() -> &'static PgxReleases {
        &SHIPPED
    }

    /// `{since, by, rerun_steps}` when a call of `gene` made with these `db_versions` is older than a
    /// CPIC change to that gene or the PharmCAT minor known on `on`; None when current or when the
    /// versions cannot be read (we never guess a call stale).
    pub fn stale(&self, gene: &str, db_versions: &Value, on: NaiveDate) -> Option<Value> {
        let on = on.format("%Y-%m-%d").to_string();
        let gene = gene.to_uppercase();
        let version = |k: &str| db_versions.get(k).and_then(Value::as_str).unwrap_or_default();
        let mut since: Vec<&str> = Vec::new();
        let mut by: Vec<String> = Vec::new();
        let cpic = version("cpic");
        if is_cpic_version(cpic) {
            let newer: Vec<&str> = self
                .cpic_changes
                .iter()
                .filter(|c| c.date.len() >= cpic.len() && c.date.as_str() <= on.as_str())
                .filter(|c| &c.date[..cpic.len()] > cpic && c.genes.contains(&gene))
                .map(|c| c.date.as_str())
                .collect();
            if let (Some(&first), Some(last)) = (newer.iter().min(), newer.iter().max()) {
                since.push(first);
                by.push(format!("CPIC {last}"));
            }
        }
        if let (Some(have), Some(p)) = (major_minor(version("pharmcat")), &self.pharmcat)
            && let Some(latest) = major_minor(&p.version)
            && have < latest
            && !p.released.is_empty()
            && p.released.as_str() <= on.as_str()
        {
            since.push(&p.released);
            by.push(format!("PharmCAT {}", p.version));
        }
        let since = since.into_iter().min()?;
        Some(json!({"since": since, "by": by, "rerun_steps": self.rerun_steps}))
    }
}

/// A PGx or HLA call's `stale` on `on` (null when no newer release is known, or for any other
/// category). CPIC guides HLA-A and HLA-B like any pharmacogene, so their calls age the same way.
fn stale_of(row: &FindingRow, on: NaiveDate) -> Value {
    if row.category != "pgx" && row.category != "hla" {
        return Value::Null;
    }
    let gene = row.gene.as_deref().unwrap_or_default();
    PgxReleases::shipped()
        .stale(gene, &row.db_versions.0, on)
        .unwrap_or(Value::Null)
}

fn day_of(as_of: Option<NaiveDate>) -> NaiveDate {
    as_of.unwrap_or_else(|| Utc::now().date_naive())
}

// ------------------------------------------------------------ PRS, chip ----

/// The reason a PRS percentile is not interpretable for this person (genomics.md 12), else None.
/// A missing match rate or ancestry counts as outside, and so does an ancestry the file calls unknown: we never
/// assume the score applies.
fn prs_refusal(value: &Value) -> Option<&'static str> {
    let matched = value.get("matched_pct").and_then(Value::as_f64);
    if matched.is_none_or(|m| m < PRS_MIN_MATCHED_PCT) {
        return Some("low_variant_match");
    }
    let pop = value
        .get("most_similar_pop")
        .and_then(Value::as_str)
        .filter(|p| !is_unknown_pop(p));
    let inside = value
        .get("evaluated_in")
        .and_then(Value::as_array)
        .is_some_and(|e| pop.is_some_and(|p| e.iter().any(|x| x.as_str() == Some(p))));
    (!inside).then_some("ancestry_outside_evaluation")
}

/// The reason a finding is a score that does not apply to this person, else None: also None for any other category.
pub(crate) fn score_refusal(category: &str, fact: &Value) -> Option<&'static str> {
    (category == "prs")
        .then(|| prs_refusal(fact.get("value").unwrap_or(&Value::Null)))
        .flatten()
}

fn is_unknown_pop(pop: &str) -> bool {
    let pop = pop.trim();
    pop.is_empty() || pop.eq_ignore_ascii_case(PRS_UNKNOWN_POP)
}

/// An ancestry group as the reference panels and the PGS Catalog write one: `EUR`, `SAS`, `NR`.
fn is_pop_code(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|p| matches!(p.len(), 2 | 3) && p.bytes().all(|b| b.is_ascii_uppercase()))
}

/// Whether an entry of a refused PRS value stays: which score it is, which groups it was compared with and evaluated
/// in, and its match rates, which say why it is refused. A list of what stays, each key only in its own form, so that a
/// position under a key OwnHealth does not know yet, or inside a known one, stays out too. What this cannot tell: the
/// condition, the trait and the panel are the file's own text, and a match rate is any number under such a name.
fn kept_when_refused(key: &str, v: &Value) -> bool {
    match key {
        "pgs_id" => v.as_str().is_some_and(is_pgs_id),
        "most_similar_pop" => is_pop_code(v),
        "evaluated_in" | "effect_evaluated_in" => v.as_array().is_some_and(|groups| groups.iter().all(is_pop_code)),
        "condition" | "trait" | "reference" => v.as_str().is_some_and(|t| t.chars().count() <= PRS_TEXT_CHARS),
        _ => (key == "matched_pct" || key.ends_with("_matched_pct")) && v.is_number(),
    }
}

/// The note on a finding that rests on two variants of one gene. It names neither the other finding nor its
/// site, which may be withheld from this reader.
const PHASE_UNKNOWN: &str = "The file reports another pathogenic or likely pathogenic variant in this gene. It is \
     not known whether the two sit on the same copy of the gene or on different copies.";

/// The note a rare P/LP typed on a chip carries: unconfirmed, with the PPV figure and its source.
fn chip_note(row: &FindingRow) -> Value {
    if CHIP_ASSAYS.contains(&row.assay.as_str()) && UNCONFIRMED_ON_CHIP.contains(&row.category.as_str()) {
        json!({"code": "chip_rare_unconfirmed", "ppv_pct": CHIP_PPV_PCT, "cite": CHIP_PPV_CITE})
    } else {
        Value::Null
    }
}

fn coverage_out(c: &CoverageRow) -> Value {
    let mut out = Map::new();
    out.insert("scope".into(), json!(c.scope));
    out.insert("target".into(), json!(c.target));
    out.insert("panel".into(), json!(c.panel));
    out.insert("state".into(), json!(c.state));
    out.insert("reason".into(), json!(c.reason));
    if let Some(fc) = c.fraction_callable
        && let Some(f) = f32_json(fc).as_f64()
    {
        out.insert("fraction_callable".into(), json!(round4(f)));
    }
    if let Some(note) = c.note.as_deref().filter(|n| !n.is_empty()) {
        out.insert("note".into(), untrusted_fact_text(Some(&json!(note))));
    }
    Value::Object(out)
}

pub(crate) fn coverage_short(c: &CoverageRow) -> Value {
    json!({
        "state": c.state,
        "reason": c.reason,
        "fraction_callable": c.fraction_callable.map_or(Value::Null, f32_json),
    })
}

/// {"gene": "FMR1", "panel": "carrier", "reason": "not_run"}; a panel entry is {"panel": id, "reason"}.
fn not_assessed(c: &CoverageRow) -> Value {
    let reason = c
        .reason
        .clone()
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "other".into());
    if c.scope == "panel" {
        return json!({"panel": c.target, "reason": reason});
    }
    let mut out = Map::new();
    out.insert(c.scope.clone(), json!(c.target));
    out.insert("panel".into(), json!(c.panel));
    out.insert("reason".into(), json!(reason));
    Value::Object(out)
}

fn title(row: &FindingRow) -> String {
    let value = row.fact_get("value").cloned().unwrap_or_else(|| json!({}));
    let head = row
        .gene
        .clone()
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| row.category.clone());
    let mut parts: Vec<String> = [&row.diplotype, &row.phenotype]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    if parts.is_empty()
        && let Some(pgs) = get(&value, "pgs_id")
    {
        let pct = value
            .get("percentile")
            .map(|p| format!("group rank: percentile {}", py_str(Some(p))))
            .unwrap_or_default();
        parts = vec![py_str(Some(pgs)), pct];
    }
    if parts.is_empty()
        && let Some(alleles) = get(&value, "alleles").and_then(Value::as_array)
    {
        parts = vec![alleles.iter().map(|a| py_str(Some(a))).collect::<Vec<_>>().join(", ")];
    }
    if parts.is_empty()
        && let Some(rsid) = row.rsid.as_deref().filter(|r| !r.is_empty())
    {
        parts = vec![rsid.to_string()];
    }
    std::iter::once(head)
        .chain(parts.into_iter().filter(|p| !p.is_empty()))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// One finding as every surface returns it. Free text is wrapped as untrusted_text. A PRS outside
/// its validated coverage or ancestry goes out without its position, without a word such as "High" that
/// stands for it, and without the file's own words on it (summary, limitations, drug guidance, why this confidence and
/// this evidence), which can quote it.
pub fn finding_out(row: &FindingRow) -> Value {
    let refusal = score_refusal(&row.category, &row.fact.0);
    let gated;
    let row = if refusal.is_some() {
        let mut r = row.clone();
        r.diplotype = None;
        r.phenotype = None;
        r.activity_score = None;
        r.guidance_cpic_version = None;
        r.guidance_src = None;
        if let Some(fact) = r.fact.0.as_object_mut() {
            fact.shift_remove("summary");
            fact.shift_remove("limitations");
            fact.shift_remove("drug_guidance");
            for (part, words) in [("evidence", "native"), ("confidence", "basis")] {
                if let Some(Value::Object(p)) = fact.get_mut(part) {
                    p.shift_remove(words);
                }
            }
            if let Some(Value::Object(v)) = fact.get_mut("value") {
                v.retain(|k, x| kept_when_refused(k, x));
            }
            if let Some(Value::Object(c)) = fact.get_mut("condition") {
                c.retain(|k, x| match k.as_str() {
                    "name" => kept_when_refused("condition", x),
                    "mondo" | "inheritance" => true,
                    _ => false,
                });
            }
        }
        gated = r;
        &gated
    } else {
        row
    };
    let prs = if row.category == "prs" {
        json!({"status": (if refusal.is_some() { "not_interpretable" } else { "interpretable" }), "reason_code": refusal})
    } else {
        Value::Null
    };
    let fact = &row.fact.0;
    let ev = fact
        .get("evidence")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let conf = fact
        .get("confidence")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let raw_variants: &[Value] = fact
        .get("variants")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let variants: Vec<Value> = raw_variants
        .iter()
        .map(|v| {
            let mut out = Map::new();
            for k in [
                "chrom",
                "pos",
                "ref",
                "alt",
                "rsid",
                "hgvs_c",
                "hgvs_p",
                "clinvar_variation_id",
                "end",
                "sv_type",
                "copy_number",
            ] {
                if let Some(x) = v.get(k).filter(|x| !x.is_null()) {
                    out.insert(k.into(), x.clone());
                }
            }
            let g = get(v, "genotype").cloned().unwrap_or_else(|| json!({}));
            for k in ["call_state", "gt", "zygosity"] {
                out.insert(k.into(), g.get(k).cloned().unwrap_or(Value::Null));
            }
            Value::Object(out)
        })
        .collect();
    let guidance: Vec<Value> = fact
        .get("drug_guidance")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|g| {
            json!({
                "drug": g.get("drug").cloned().unwrap_or(Value::Null),
                "rxnorm": g.get("rxnorm").cloned().unwrap_or(Value::Null),
                "source": g.get("source").cloned().unwrap_or(Value::Null),
                "level": g.get("level").cloned().unwrap_or(Value::Null),
                "phenotype": g.get("phenotype").cloned().unwrap_or(Value::Null),
                "recommendation": untrusted_fact_text(g.get("recommendation").map(|r| r.get("text").unwrap_or(r))),
                "url": g.get("url").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let clinvar = raw_variants
        .iter()
        .find(|v| get(v, "clinvar_variation_id").is_some())
        .map_or(Value::Null, |first| {
            json!({
                "variation_id": first.get("clinvar_variation_id").cloned().unwrap_or(Value::Null),
                "stars": ev.get("clinvar_stars").cloned().unwrap_or(Value::Null),
                "native": ev.get("native").cloned().unwrap_or(Value::Null),
            })
        });
    // One name per drug, in first-seen order: CPIC and DPWG can both cover the same drug. A text written for another
    // result keeps its place and its label here, because it is what the file says, but it names no drug of this result.
    let mut drugs: Vec<Value> = Vec::new();
    for g in guidance.iter().filter(|g| !label_contradicts(row, g)) {
        if !drugs.contains(&g["drug"]) {
            drugs.push(g["drug"].clone());
        }
    }
    let limitations: Vec<Value> = fact
        .get("limitations")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|t| untrusted_fact_text(Some(t)))
        .collect();
    let mut out = json!({
        "id": row.fact_id,
        "category": row.category,
        "gene": row.gene,
        "title": title(row),
        "diplotype": row.diplotype,
        "phenotype": row.phenotype,
        "activity_score": row.activity_score,
        "value": get(fact, "value").cloned().unwrap_or_else(|| json!({})),
        "rsid": row.rsid,
        "hgvs": row.hgvs,
        "zygosity": row.zygosity,
        "variants": variants,
        "clinvar": clinvar,
        "condition": fact.get("condition").cloned().unwrap_or(Value::Null),
        "evidence": row.evidence,
        "evidence_native": ev.get("native").cloned().unwrap_or(Value::Null),
        "confidence": row.confidence,
        "confidence_basis": conf.get("basis").cloned().unwrap_or(Value::Null),
        "call_state": row.call_state,
        "status": row.status,
        "verification": row.verification_status,
        "sensitive": row.sensitive,
        "hidden_by_default": fact.get("hidden_by_default").is_some_and(truthy),
        "confirm_clinically": fact.get("confirm_clinically").is_some_and(truthy),
        "summary": untrusted_fact_text(fact.get("summary")),
        "limitations": limitations,
        "drugs": drugs,
        "drug_guidance": guidance,
        "guidance_cpic_version": row.guidance_cpic_version,
        "guidance_src": row.guidance_src,
        "related_loinc": get(fact, "related_loinc").cloned().unwrap_or_else(|| json!([])),
        "source": {"assay": row.assay, "tool": row.owngenome_version, "sample_id": row.sample_id},
        "prs": prs,
        "chip_note": chip_note(row),
        "src": row.src_id,
    });
    if row.unknown_phase {
        out["phase_note"] = json!({"code": "phase_unknown", "text": PHASE_UNKNOWN});
    }
    out
}

fn rank(list: &[&str], v: &str) -> usize {
    list.iter().position(|x| *x == v).unwrap_or(usize::MAX)
}

fn is_hla(r: &FindingRow) -> bool {
    r.gene.as_deref().is_some_and(|g| g.starts_with("HLA-"))
}

fn marker_result(r: &FindingRow) -> Option<(String, bool)> {
    let result = crate::hla_marker_result(r.gene.as_deref()?, &r.fact.0["value"], r.call_state.as_deref())?;
    (result.1 || matches!(r.confidence.as_str(), "high" | "medium")).then_some(result)
}

fn known_result(r: &FindingRow) -> bool {
    if crate::is_unread(r.call_state.as_deref()) {
        return false;
    }
    match r
        .phenotype
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "unknown" | "no result" | "indeterminate" => false,
        "" => r.activity_score.is_some() || r.diplotype.is_some() || r.call_state.is_some(),
        _ => true,
    }
}

fn guidance_matches_call(source: &FindingRow, winner: &FindingRow, own: bool) -> bool {
    if is_hla(winner) {
        // PGx ids can cover different markers with a null phenotype.
        return match marker_result(winner) {
            Some(m) => marker_result(source) == Some(m),
            // without a marker, only its own text, and only for a positive that its phenotype names
            None => {
                own && crate::hla_positive_by_phenotype(
                    winner.gene.as_deref().unwrap_or_default(),
                    &winner.fact.0["value"],
                    winner.call_state.as_deref(),
                    winner.phenotype.as_deref(),
                    winner.diplotype.as_deref(),
                )
            }
        };
    }
    if own {
        return true;
    }
    if source.gene.as_deref() == Some("CYP2C9")
        && crate::unread_cyp2c9(source.call_state.as_deref(), &source.fact.0["value"])
        && source.fact.0["drug_guidance"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|g| guidance_matches(g, "RxNorm:8183", Some("phenytoin")))
    {
        return false;
    }
    // Another score, genotype or variant can mean another dose, so the two files must give the same result to the
    // letter. A result without a phenotype, a score and a genotype says too little to compare.
    let given = winner.phenotype.is_some() || winner.activity_score.is_some() || winner.diplotype.is_some();
    let (from, to) = (&source.fact.0, &winner.fact.0);
    given
        && known_result(winner)
        && source.call_state == winner.call_state
        && from["value"] == to["value"]
        && from["variants"] == to["variants"]
}

fn pgx_result_of(r: &FindingRow) -> PgxResult {
    PgxResult::new(
        r.gene.as_deref().unwrap_or_default(),
        r.phenotype.as_deref(),
        r.activity_score,
        r.diplotype.as_deref(),
    )
}

/// 1 for a guidance entry with a text that can be quoted, else 0: a missing, empty or blank text says nothing.
fn quotable(g: &Value) -> u8 {
    let text = g.get("recommendation").map(|r| r.get("text").unwrap_or(r));
    u8::from(text.and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()))
}

/// The best rank that `rank` gives an entry of the row's own guidance.
fn guidance_rank(r: &FindingRow, rank: impl Fn(&Value) -> u8) -> u8 {
    let entries = r.fact.0.get("drug_guidance").and_then(Value::as_array);
    entries.into_iter().flatten().map(rank).max().unwrap_or(0)
}

/// Whether a guidance entry is written for another result than the row's, by the rule that [`label_fits`] uses. An
/// entry without a label, and one that the row gives no phenotype, score or marker to compare with, contradicts
/// nothing: it is then the only thing the file says about the result.
fn label_contradicts(row: &FindingRow, g: &Value) -> bool {
    if g.get("phenotype").and_then(Value::as_str).is_none() {
        return false;
    }
    let comparable = if is_hla(row) {
        marker_result(row).is_some()
    } else {
        let gene = row.gene.as_deref().unwrap_or_default();
        let scored = row.activity_score.and_then(|score| pgx_result::scored_as(gene, score));
        row.phenotype.is_some() || scored.is_some()
    };
    comparable && !label_fits(row, g)
}

/// Whether a guidance entry is written for the result of `winner`. An entry without a label is. The drug check reads
/// phenytoin by the CYP2C9 score, so a phenotype that the file gives beside another score does not count there.
fn label_fits(winner: &FindingRow, g: &Value) -> bool {
    let Some(label) = g.get("phenotype").and_then(Value::as_str) else {
        return true;
    };
    if is_hla(winner) {
        return marker_result(winner).is_none_or(|(m, positive)| crate::hla_label_fits(&m, positive, Some(label)));
    }
    let gene = winner.gene.as_deref().unwrap_or_default();
    // the score stands in for a phenotype the file does not give, and for phenytoin it decides
    let phenytoin = gene == "CYP2C9" && guidance_matches(g, "RxNorm:8183", Some("phenytoin"));
    let by_score = winner
        .activity_score
        .filter(|_| phenytoin || winner.phenotype.is_none())
        .and_then(|score| pgx_result::scored_as(gene, score));
    pgx_result::label_fits(gene, by_score.or(winner.phenotype.as_deref()), label)
}

/// One row per fact id across sources: a call wins over a site that was not read, then the higher
/// confidence wins, then the newer import. The count of sources is
/// kept. Drug guidance is quoted from the source with the newest CPIC version that carries guidance
/// for the winning result (genomics.md 4), so an older call never brings older guidance with it. A source
/// whose guidance has no text to quote, or only texts written for another result, never hides one that has.
pub fn dedupe(rows: Vec<FindingRow>) -> Vec<FindingRow> {
    dedupe_with(rows, |_| true, quotable)
}

// Visibility restricts which source can supply a quote. It must never change
// which finding wins, including a winner hidden by the gate or evidence level.
// `rank` says how well a guidance entry can be quoted, 0 for not at all. It comes before the version.
fn dedupe_with(
    rows: Vec<FindingRow>,
    visible: impl Fn(&FindingRow) -> bool,
    rank_entry: impl Fn(&Value) -> u8,
) -> Vec<FindingRow> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<FindingRow>> = HashMap::new();
    let mut best: HashMap<String, usize> = HashMap::new();
    for r in rows {
        let fid = r.fact_id.clone();
        let group = groups.entry(fid.clone()).or_insert_with(|| {
            order.push(fid.clone());
            Vec::new()
        });
        let order = |r: &FindingRow| {
            (
                is_unread(r.call_state.as_deref()),
                rank(&CONFIDENCE, &r.confidence),
                -r.imported_at.timestamp_micros(),
            )
        };
        let better = match best.get(&fid) {
            None => true,
            Some(&i) => order(&r) < order(&group[i]),
        };
        group.push(r);
        if better {
            best.insert(fid, group.len() - 1);
        }
    }
    let mut out = Vec::new();
    for fid in order {
        let (Some(group), Some(&bi)) = (groups.get(&fid), best.get(&fid)) else {
            continue;
        };
        let winner = &group[bi];
        let mut r = winner.clone();
        r.n_sources = group.len();
        // a text that can be quoted for this result first, then the newest CPIC version
        // on a tie the winning call's own guidance (Python's max keeps the
        // first maximal element)
        let mut source: Option<(usize, (u8, String, bool))> = None;
        let fitting = |e: &Value| if label_fits(winner, e) { rank_entry(e) } else { 0 };
        for (i, g) in group.iter().enumerate() {
            if !visible(g)
                || !g.fact.0.get("drug_guidance").is_some_and(truthy)
                || !guidance_matches_call(g, winner, i == bi)
            {
                continue;
            }
            let k = (guidance_rank(g, fitting), g.cpic_version(), i == bi);
            if source.as_ref().is_none_or(|(_, cur)| k > *cur) {
                source = Some((i, k));
            }
        }
        if let Some((si, _)) = &source {
            if *si != bi
                && let (Some(obj), Some(dg)) = (r.fact.0.as_object_mut(), group[*si].fact.0.get("drug_guidance"))
            {
                obj.insert("drug_guidance".into(), dg.clone());
            }
            r.guidance_cpic_version = Some(group[*si].cpic_version()).filter(|v| !v.is_empty());
            r.guidance_src = Some(group[*si].src_id.clone());
        } else {
            if is_hla(winner)
                && let Some(fact) = r.fact.0.as_object_mut()
            {
                fact.shift_remove("drug_guidance");
            }
            r.guidance_cpic_version = None;
            r.guidance_src = None;
        }
        out.push(r);
    }
    out
}

fn sort_key(r: &FindingRow) -> (String, usize, String, String) {
    (
        r.evidence.clone(),
        CATEGORIES.iter().position(|c| *c == r.category).unwrap_or(99),
        r.gene.as_deref().unwrap_or_default().to_uppercase(),
        r.fact_id.clone(),
    )
}

pub fn assay_out(ds: &DatasetRow) -> Value {
    let detail = &ds.assay_detail.0;
    let producer = &ds.producer.0;
    let f = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "type": ds.assay,
        "platform": f(detail, "platform"),
        "build": ds.build,
        "mean_depth": f(detail, "mean_depth"),
        "callable_fraction": f(detail, "callable_fraction"),
        "source_tool": ds.owngenome_version,
        "generated_utc": f(producer, "generated_utc"),
        "imported_at": py_isoformat_utc(&ds.imported_at),
        "raw_files": {
            "vcf": ds.vcf.is_some(),
            "gvcf": ds.gvcf.is_some(),
            "chip_sites": ds.sites.is_some(),
        },
        "src": ds.src_id,
    })
}

/// Where a dataset's files live: each file the facts file lists, with whether OwnHealth holds its bytes
/// (`attached`), and the reads or VCF the run started from when the facts file names them. The sizes show only to a
/// caller who may open the files (`opens`, #599).
pub fn files_out(ds: &DatasetRow, opens: bool) -> Value {
    let sized = |mut file: Value| {
        if !opens && let Some(bytes) = file.get_mut("bytes") {
            *bytes = Value::Null;
        }
        file
    };
    let held = |role: &str| match role {
        "calls_vcf" => ds.vcf.is_some(),
        "gvcf" => ds.gvcf.is_some(),
        "chip_sites" => ds.sites.is_some(),
        _ => false,
    };
    let files: Vec<Value> = ds
        .files
        .0
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let mut f = sized(f.clone());
            let attached = f
                .get("attached")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| held(f.get("role").and_then(Value::as_str).unwrap_or_default()));
            if let Some(o) = f.as_object_mut() {
                o.insert("attached".into(), Value::Bool(attached));
            }
            f
        })
        .collect();
    json!({
        "src": ds.src_id,
        "sample_id": ds.sample_id,
        "assay": ds.assay,
        "imported_at": py_isoformat_utc(&ds.imported_at),
        "files": files,
        "inputs": ds.inputs.0.as_array().into_iter().flatten().cloned().map(sized).collect::<Vec<_>>(),
    })
}

/// The coverage notes of the datasets on file: `(code, assay, English text)`. The code and assay let
/// the UI say the note in its language; MCP sends the English text. Two datasets with the same gap
/// (two WGS imports with no VCF) give one note: each line is said once.
pub fn dataset_notes(datasets: &[DatasetRow]) -> Vec<(&'static str, String, String)> {
    let mut out: Vec<(&'static str, String, String)> = Vec::new();
    for ds in datasets {
        let kind = ds.assay.as_str();
        if ds.vcf.is_none() {
            out.push((
                "no_vcf",
                kind.to_string(),
                format!("{kind}: no VCF on file, so variant lookups can only answer sites the findings cite."),
            ));
        } else if ["wgs", "wes", "long_read"].contains(&kind) && ds.gvcf.is_none() {
            out.push((
                "variant_only_vcf",
                kind.to_string(),
                format!("{kind}: variant-only VCF; a site with no record cannot be told from reference (no_call)."),
            ));
        }
        if ["chip", "chip_imputed"].contains(&kind) {
            out.push((
                "chip_unconfirmed",
                kind.to_string(),
                format!(
                    "Chip: rare pathogenic calls are unconfirmed (about {CHIP_PPV_PCT}% of very rare array calls \
                     were real in UK Biobank, PMID 33589468) and a negative is not reassurance."
                ),
            ));
        }
    }
    out.push((
        "no_cram",
        String::new(),
        "CRAM/BAM not on file: structural variant, CYP2D6 and HLA re-calls are not possible here.".into(),
    ));
    let mut said = HashSet::new();
    out.retain(|(_, _, text)| said.insert(text.clone()));
    out
}

pub fn dataset_limitations(datasets: &[DatasetRow]) -> Vec<String> {
    dataset_notes(datasets).into_iter().map(|(_, _, text)| text).collect()
}

/// What `list_findings` answers (Python's `Findings` dataclass, same field order).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Findings {
    pub findings: Vec<Value>,
    pub not_assessed: Vec<Value>,
    pub withheld_sensitive: i64,
    /// Whether the minor rule applies to this person: 1 or 0, never a count. A number, or one that moves with a
    /// filter, would tell a guardian that something is hidden.
    pub withheld_minor: i64,
    pub db_versions: Value,
    pub assay: Option<Value>,
    pub coverage: Vec<Value>,
    pub limitations: Vec<String>,
    /// `{code, assay}` per limitation, in the same order (the UI's words for them).
    #[serde(skip)]
    pub limitation_codes: Vec<Value>,
    /// Upper-case genes with a withheld PGx or HLA call, or one under the evidence level asked for, so
    /// the gene grid never reads them as "no finding".
    #[serde(skip)]
    pub withheld_genes: Vec<String>,
    /// Category and gene of each finding counted in `withheld_sensitive`, for the locked rows of the
    /// Genome page. Never in an answer to an agent.
    #[serde(skip)]
    pub locked: Vec<(String, Option<String>)>,
}

/// Gated findings, strongest evidence first. `min_evidence` is the weakest level included (E2 shows
/// E1 and E2; E4 also shows hidden-by-default facts). With `gene`, the coverage entry comes first and
/// a gene with no finding answers its coverage state, never an empty silence.
pub async fn collect_findings(
    conn: &mut PgConnection,
    profile_id: Uuid,
    gate: &Gate,
    q: &crate::FindingsQuery<'_>,
) -> Result<Findings> {
    let category = q.category;
    let gene = q.gene;
    let min_evidence = q.min_evidence.unwrap_or("E2");
    let known_at = q.known_at.or_else(|| as_of_bound(q.as_of));
    if !EVIDENCE.contains(&min_evidence) {
        return Err(Error::Invalid(format!(
            "min_evidence must be one of {}",
            py_tuple(&EVIDENCE)
        )));
    }
    if let Some(c) = category
        && !CATEGORIES.contains(&c)
    {
        return Err(Error::Invalid(format!(
            "category must be one of {}",
            py_tuple(&CATEGORIES)
        )));
    }
    let datasets = current_datasets(&mut *conn, profile_id, known_at).await?;
    let mut result = Findings {
        db_versions: json!({}),
        withheld_minor: i64::from(gate.minor && !q.for_backup),
        ..Default::default()
    };
    let Some(newest) = datasets.first() else {
        result.limitations =
            vec!["No genome data on file for this profile. OwnGenome produces genome-facts.json.".into()];
        result.limitation_codes = vec![json!({"code": "no_genome", "assay": null})];
        return Ok(result);
    };
    result.assay = Some(assay_out(newest));
    result.db_versions = match &newest.db_versions.0 {
        Value::Object(m) => Value::Object(m.clone()),
        _ => json!({}),
    };
    let notes = dataset_notes(&datasets);
    result.limitation_codes = notes
        .iter()
        .map(|(code, assay, _)| json!({"code": code, "assay": (!assay.is_empty()).then_some(assay)}))
        .collect();
    result.limitations = notes.into_iter().map(|(_, _, text)| text).collect();
    let want_gene = gene.map(|g| g.trim().to_uppercase()).filter(|g| !g.is_empty());
    let ids: HashSet<Uuid> = datasets.iter().map(|d| d.id).collect();

    let mut shown = Vec::new();
    let mut has_call = false;
    let below = |r: &FindingRow| {
        r.evidence.as_str() > min_evidence
            || (r.fact.0.get("hidden_by_default").is_some_and(truthy) && min_evidence != "E4")
    };
    // Keep the locked counts, but never merge a hidden source into a visible one.
    let may_quote = |r: &FindingRow| ids.contains(&r.dataset_id) && withheld_reason(r, gate).is_none() && !below(r);
    let stored = visible_rows(&mut *conn, profile_id, known_at).await?;
    // for a backup the order before #561: a hidden or retracted copy can win here, and then the finding does not show
    let rows = if q.for_backup {
        stored
    } else {
        taking_part(stored, &ids, gate)
    };
    // a copy that the minor rule keeps back is not among them, so no answer counts it
    let mut hidden_sources: HashMap<String, usize> = HashMap::new();
    if q.hidden_as_absent {
        for r in rows.iter().filter(|r| withheld_reason(r, gate).is_some()) {
            *hidden_sources.entry(r.fact_id.clone()).or_default() += 1;
        }
    }
    for mut r in dedupe_with(rows, may_quote, quotable) {
        if !ids.contains(&r.dataset_id) {
            continue;
        }
        if let Some(g) = &want_gene
            && r.gene.as_deref().unwrap_or_default().to_uppercase() != *g
        {
            continue;
        }
        // a row the minor rule keeps back is not among them, except for a backup: the answer is the one of a
        // child whose file does not hold this result
        let why = withheld_reason(&r, gate);
        if q.hidden_as_absent {
            // a child's one copy may show only because of a second variant, and that one may be hidden
            if why.is_some() || (gate.minor && r.unknown_phase) {
                continue;
            }
            r.n_sources -= hidden_sources.get(&r.fact_id).copied().unwrap_or_default();
        }
        // read before every filter: a call the filters or the gate hide is still a call. A row that was not
        // read is none, but a hidden one is not told apart: that would say something of a hidden result
        has_call |=
            (r.category == "pgx" || r.category == "hla") && (why.is_some() || !is_unread(r.call_state.as_deref()));
        if category.is_some_and(|c| r.category != c) {
            continue;
        }
        // only a hidden PGx or HLA call makes a gene box untrue; any other hidden result stays unnamed
        if why.is_some()
            && (r.category == "pgx" || r.category == "hla")
            && let Some(g) = r.gene.as_deref().map(str::to_uppercase)
            && !result.withheld_genes.contains(&g)
        {
            result.withheld_genes.push(g);
        }
        if why == Some("minor") {
            result.withheld_minor += 1;
            continue;
        }
        if why.is_some() {
            result.withheld_sensitive += 1;
            result.locked.push((r.category, r.gene));
            continue;
        }
        if below(&r) {
            // a PGx or HLA call under the level asked for is hidden, never "no call in the file"; a row that
            // was not read is no call at any level
            if (r.category == "pgx" || r.category == "hla")
                && !is_unread(r.call_state.as_deref())
                && let Some(g) = r.gene.as_deref().map(str::to_uppercase)
                && !result.withheld_genes.contains(&g)
            {
                result.withheld_genes.push(g);
            }
            continue;
        }
        shown.push(r);
    }
    shown.sort_by_key(sort_key);
    let on = day_of(q.as_of);
    result.findings = shown
        .iter()
        .map(|r| {
            let mut f = finding_out(r);
            if let Some(o) = f.as_object_mut() {
                o.insert("n_sources".into(), json!(r.n_sources));
                o.insert("stale".into(), stale_of(r, on));
            }
            f
        })
        .collect();

    let ds_ids: Vec<Uuid> = datasets.iter().map(|d| d.id).collect();
    let cov = coverage_rows(&mut *conn, &ds_ids).await?;
    let newest_cov: Vec<&CoverageRow> = cov.iter().filter(|c| c.dataset_id == newest.id).collect();
    result.not_assessed = newest_cov
        .iter()
        .filter(|c| c.state == "not_assessed")
        .map(|c| not_assessed(c))
        .collect();
    if let Some(g) = &want_gene {
        // the row of a panel is no answer on a gene, although "cpic" and "carrier" read as gene symbols
        result.coverage = newest_cov
            .iter()
            .filter(|c| c.scope != "panel" && c.target.to_uppercase() == *g)
            .map(|c| coverage_out(c))
            .collect();
        result.not_assessed.retain(|n| {
            n.get("gene")
                .map(|x| py_str(Some(x)))
                .unwrap_or_default()
                .to_uppercase()
                == *g
        });
        // A normal call is a row too, so a pharmacogene with no PGx or HLA row has no usable call: unknown,
        // never a negative. The reason comes from the newest dataset that covers the gene, on
        // any panel (RYR1 is on the ACMG list, CFTR on the carrier list); the missing call is CPIC's.
        // A `<GENE>-SV` target is that gene's structural variants, not a gene with a call of its own.
        let covering = ds_ids.iter().find_map(|d| {
            cov.iter()
                .find(|c| c.dataset_id == *d && c.scope == "gene" && c.target.to_uppercase() == *g)
        });
        let pharmacogene = CPIC_GUIDELINE_GENES.contains(&g.as_str())
            || (covering.is_some_and(|c| c.panel.as_deref() == Some("cpic")) && !g.ends_with("-SV"));
        if matches!(category, None | Some("pgx" | "hla")) && pharmacogene && !has_call && result.not_assessed.is_empty()
        {
            let reason = match covering {
                None => json!("not_in_coverage_map"),
                Some(c) if c.state == "not_assessed" => not_assessed(c)["reason"].clone(),
                // true with a hidden call and without one
                Some(_) if q.hidden_as_absent => json!("no_visible_call"),
                // for a minor the file may hold one that the minor rule keeps back
                Some(_) if gate.minor => json!("none_or_withheld"),
                Some(_) => json!("no_call"),
            };
            result
                .not_assessed
                .push(json!({"gene": g, "panel": "cpic", "reason": reason}));
        }
        if result.not_assessed.is_empty()
            && result.coverage.is_empty()
            && result.findings.is_empty()
            && result.withheld_sensitive == 0
        {
            result.not_assessed.push(json!({
                "gene": gene.unwrap_or_default().trim(),
                "panel": null,
                "reason": "not_in_coverage_map",
            }));
        }
    } else {
        result.coverage = newest_cov.iter().map(|c| coverage_out(c)).collect();
    }
    Ok(result)
}

/// Python's repr of a tuple of strings: `('E1', 'E2', 'E3', 'E4')`.
fn py_tuple(items: &[&str]) -> String {
    format!(
        "({})",
        items.iter().map(|i| format!("'{i}'")).collect::<Vec<_>>().join(", ")
    )
}

// ----------------------------------------------------------------- drug ----

/// The genes of every CPIC guideline (CPIC API, 2026-11-17). Wider than the drug snapshot's genes, which it must contain.
const CPIC_GUIDELINE_GENES: [&str; 31] = [
    "ABCG2", "ADRA2C", "ADRB1", "ADRB2", "CACNA1S", "CFTR", "COMT", "CYP2B6", "CYP2C19", "CYP2C9", "CYP2D6", "CYP3A5",
    "CYP4F2", "DPYD", "G6PD", "GRK4", "GRK5", "HLA-A", "HLA-B", "HTR2A", "IFNL3", "MT-RNR1", "NAT2", "NUDT15", "OPRM1",
    "RYR1", "SLC6A4", "SLCO1B1", "TPMT", "UGT1A1", "VKORC1",
];

/// Whether a drug-response call in `gene` (upper case) guides prescriptions, so that a child's guardians see it
/// although the gene is on the carrier panel. CFTR is on CPIC's list too, for ivacaftor, but that call names the
/// child's cystic fibrosis variant: with one copy it says that the child is a carrier, and guides no drug.
pub(crate) fn is_guided_drug_gene(gene: &str) -> bool {
    gene != "CFTR" && CPIC_GUIDELINE_GENES.contains(&gene)
}

struct CpicDrug {
    name: Option<String>,
    genes: Vec<String>,
}

/// CPIC drug id -> {name, genes} from the CPIC API snapshot lane E ships (CC0).
static CPIC_PAIRS: LazyLock<BTreeMap<String, CpicDrug>> = LazyLock::new(|| {
    let mut out: BTreeMap<String, CpicDrug> = BTreeMap::new();
    let Ok(doc) = serde_json::from_str::<Value>(CPIC_SNAPSHOT) else {
        return out;
    };
    for p in doc.get("pairs").and_then(Value::as_array).into_iter().flatten() {
        let (Some(drug), Some(gene)) = (
            p.get("drugid").and_then(Value::as_str),
            p.get("genesymbol").and_then(Value::as_str),
        ) else {
            continue;
        };
        let entry = out.entry(drug.to_string()).or_insert_with(|| CpicDrug {
            name: p.get("drugname").and_then(Value::as_str).map(str::to_string),
            genes: Vec::new(),
        });
        if !entry.genes.iter().any(|g| g == gene) {
            entry.genes.push(gene.to_string());
        }
    }
    out
});

pub fn drug_genes(cpic_drug_id: &str) -> (Option<String>, Vec<String>) {
    CPIC_PAIRS
        .get(cpic_drug_id)
        .map_or((None, Vec::new()), |e| (e.name.clone(), e.genes.clone()))
}

fn guidance_matches(g: &Value, cpic_drug_id: &str, name: Option<&str>) -> bool {
    let rx = cpic_drug_id.split_once(':').map(|(_, r)| r).filter(|r| !r.is_empty());
    let rxnorm = g.get("rxnorm").and_then(Value::as_str);
    let drug = g
        .get("drug")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    rx.is_some_and(|rx| rxnorm.is_some_and(|r| r == rx || r == cpic_drug_id))
        || name.is_some_and(|n| !n.is_empty() && drug == n.to_lowercase())
        || drug == cpic_drug_id.to_lowercase()
}

/// A result that changes the guidance: a positive HLA allele; a phenotype (the finding's, else the
/// matched guidance's) that is not normal; with neither, a non-reference call. Never one that was not read.
fn actionable(f: &Value, guidance: &[Value]) -> bool {
    if is_unread(f["call_state"].as_str()) {
        return false;
    }
    if f["category"] == "hla" {
        return f["value"].get("present") == Some(&Value::Bool(true));
    }
    let phenotype = f["phenotype"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| {
            // an activity score says which phenotype the result is; a label of the file cannot overrule it
            let gene = f["gene"].as_str().unwrap_or_default();
            let score = f["activity_score"].as_f64();
            score.and_then(|s| pgx_result::scored_as(gene, s)).map(str::to_string)
        })
        .or_else(|| {
            guidance
                .iter()
                .find_map(|g| g.get("phenotype").and_then(Value::as_str).filter(|p| !p.is_empty()))
                .map(str::to_string)
        });
    match phenotype {
        Some(p) => !NORMAL_PHENOTYPE.is_match(&p),
        None => f["call_state"] == "alt",
    }
}

/// `actionable` read against the finding's own drug guidance: the gene grid frames by it and the PGx
/// tile counts by it, so the two never disagree.
pub fn actionable_call(f: &Value) -> bool {
    actionable(f, f["drug_guidance"].as_array().map_or(&[], Vec::as_slice))
}

/// The usual winner of each finding. When visible files give different results for it, one row for each of the
/// other results follows (#567). A withheld winner still withholds the finding.
fn every_result(
    rows: Vec<FindingRow>,
    visible: impl Fn(&FindingRow) -> bool + Copy,
    rank: impl Fn(&Value) -> u8 + Copy,
) -> Vec<FindingRow> {
    let called =
        |r: &FindingRow| !is_unread(r.call_state.as_deref()) && !is_unread(r.fact.0["value"]["call_state"].as_str());
    let mut out = Vec::new();
    for winner in dedupe_with(rows.clone(), visible, rank).into_iter().filter(visible) {
        let mut by_result: BTreeMap<PgxResult, Vec<FindingRow>> = BTreeMap::new();
        for r in rows
            .iter()
            .filter(|r| r.fact_id == winner.fact_id && visible(r) && called(r))
        {
            by_result.entry(pgx_result_of(r)).or_default().push(r.clone());
        }
        let different = any_differ(&by_result.keys().cloned().collect::<Vec<_>>());
        by_result.remove(&pgx_result_of(&winner));
        out.push(winner);
        if different {
            out.extend(by_result.into_values().flat_map(|g| dedupe_with(g, visible, rank)));
        }
    }
    out
}

/// Every visible HLA row reaches marker selection. Other genes keep their
/// usual winner, even when the sensitive switch then hides that winner, and
/// show each other result beside it. A row the minor rule keeps back takes no
/// part. A row the gate withholds is not returned and supplies no quote. `rank` says how well an entry can be
/// quoted for the drug.
pub fn drug_rows(
    stored: Vec<FindingRow>,
    ids: &HashSet<Uuid>,
    gate: &Gate,
    rank: impl Fn(&Value) -> u8 + Copy,
) -> Vec<FindingRow> {
    let eligible = |r: &FindingRow| {
        ids.contains(&r.dataset_id)
            && matches!(r.category.as_str(), "pgx" | "hla")
            && withheld_reason(r, gate).is_none()
    };
    let (mut rows, other): (Vec<_>, _) = taking_part(stored, ids, gate).into_iter().partition(is_hla);
    rows.retain(eligible);
    rows.extend(every_result(other, eligible, rank));
    rows
}

/// The row whose guidance for a drug an HLA row quotes: among `rows`, the newest CPIC version with an entry that
/// fits the same marker and result (genomics.md 4). It never changes which row answers. The other genes went
/// through [`dedupe_with`], which picks their guidance.
fn guidance_row<'a>(r: &'a FindingRow, rows: &[&'a FindingRow], rank: impl Fn(&Value) -> u8) -> &'a FindingRow {
    let Some((marker, positive)) = is_hla(r).then(|| marker_result(r)).flatten() else {
        return r;
    };
    let quotes = |o: &FindingRow| guidance_rank(o, |g| if label_fits(r, g) { rank(g) } else { 0 });
    rows.iter()
        .copied()
        .filter(|o| marker_result(o).is_some_and(|(m, p)| m == marker && p == positive) && quotes(o) > 0)
        .max_by_key(|o| {
            (
                quotes(o),
                o.cpic_version(),
                o.src_id == r.src_id,
                o.imported_at,
                o.src_id.clone(),
            )
        })
        .unwrap_or(r)
}

/// PGx (and HLA) findings relevant to one drug: one entry per gene CPIC ties to the drug (from
/// `genes`, else the CPIC snapshot pairs) plus any gene whose facts carry guidance for it. A gene with no
/// PGx or HLA row is `not_assessed`, whatever its `coverage` says: a normal call is a row too, so a missing
/// row is unknown, never a negative. A row that was not read is `not_assessed` too, with its `call_state`.
/// Sensitive findings are never returned here, and neither is one the minor rule withholds: its gene reads
/// `not_assessed`, as a gene without a row does.
pub async fn pgx_for_drug_with(
    conn: &mut PgConnection,
    profile_id: Uuid,
    cpic_drug_id: &str,
    as_of: Option<NaiveDate>,
    genes: Option<&[String]>,
    drug_name: Option<&str>,
) -> Result<Vec<Value>> {
    let (snap_name, snap_genes) = drug_genes(cpic_drug_id);
    let name = drug_name.map(str::to_string).or(snap_name);
    let mut wanted: Vec<String> = genes
        .map_or(snap_genes, <[String]>::to_vec)
        .iter()
        .map(|g| g.to_uppercase())
        .collect();
    let profile = get_profile(&mut *conn, profile_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("profile {profile_id}")))?;
    let minor = profile.is_minor_now_or_on(day_of(as_of), majority(&mut *conn, profile.household_id).await?);
    let gate = Gate::new(false, minor);
    let datasets = current_datasets(&mut *conn, profile_id, as_of_bound(as_of)).await?;
    let ids: HashSet<Uuid> = datasets.iter().map(|d| d.id).collect();
    let stored = visible_rows(&mut *conn, profile_id, as_of_bound(as_of)).await?;
    // the drug check quotes the DPWG text of a file, so an entry of another guideline never hides one
    let rank = |g: &Value| {
        if !guidance_matches(g, cpic_drug_id, name.as_deref()) {
            return 0;
        }
        // phenytoin: with no HLA-B result, or a score that contradicts the phenotype, the check quotes only a text with a
        // label. With both results known a label still says which dose a text is for, so it comes first there too
        let labelled = cpic_drug_id == "RxNorm:8183" && g["phenotype"].is_string();
        let from_dpwg = if labelled { 3 } else { 2 };
        quotable(g) * if g["source"] == "DPWG" { from_dpwg } else { 1 }
    };
    let rows = drug_rows(stored, &ids, &gate, rank);
    for r in &rows {
        let guidance = r.fact.0.get("drug_guidance").and_then(Value::as_array);
        if guidance
            .into_iter()
            .flatten()
            .any(|g| guidance_matches(g, cpic_drug_id, name.as_deref()))
        {
            let gene = r.gene.as_deref().unwrap_or_default().to_uppercase();
            if !gene.is_empty() && !wanted.contains(&gene) {
                wanted.push(gene);
            }
        }
    }
    let newest: Vec<Uuid> = datasets.first().map(|d| d.id).into_iter().collect();
    let mut cov: HashMap<String, CoverageRow> = HashMap::new();
    for c in coverage_rows(&mut *conn, &newest).await? {
        cov.insert(c.target.to_uppercase(), c);
    }
    let mut out = Vec::new();
    for gene in wanted {
        let mut hits: Vec<&FindingRow> = rows
            .iter()
            .filter(|r| r.gene.as_deref().unwrap_or_default().to_uppercase() == gene)
            .collect();
        hits.sort_by_key(|r| sort_key(r));
        let c = cov.get(&gene);
        let coverage = c.map_or(Value::Null, |c| json!({"state": c.state, "reason": c.reason}));
        if hits.is_empty() {
            out.push(
                json!({"gene": gene, "status": "not_assessed", "coverage": coverage, "call_state": null, "guidance": []}),
            );
            continue;
        }
        for &r in &hits {
            let f = finding_out(r);
            let source = guidance_row(r, &hits, rank);
            let guidance: Vec<Value> = finding_out(source)["drug_guidance"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|g| guidance_matches(g, cpic_drug_id, name.as_deref()))
                .cloned()
                .collect();
            // a row without guidance for this drug names no file and no version for one
            let quoted_version = if guidance.is_empty() {
                Value::Null
            } else if is_hla(r) {
                json!(Some(source.cpic_version()).filter(|v| !v.is_empty()))
            } else {
                f["guidance_cpic_version"].clone()
            };
            out.push(json!({
                "gene": r.gene,
                "status": if is_unread(r.call_state.as_deref()) { "not_assessed" } else { "found" },
                "fact_id": f["id"],
                "category": f["category"],
                "diplotype": f["diplotype"],
                "phenotype": f["phenotype"],
                "activity_score": f["activity_score"],
                "value": f["value"],
                "evidence": f["evidence"],
                "evidence_native": f["evidence_native"],
                "confidence": f["confidence"],
                "confidence_basis": f["confidence_basis"],
                "call_state": f["call_state"],
                "actionable": actionable(&f, &guidance),
                "guidance": guidance,
                "guidance_cpic_version": quoted_version,
                "guidance_src": (!guidance.is_empty()).then(|| source.guidance_src.as_ref().unwrap_or(&source.src_id)),
                "coverage": coverage,
                "stale": stale_of(r, day_of(as_of)),
                "src": f["src"],
            }));
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------- grid ----

/// The genes CPIC ties to a drug in the shipped snapshot, upper-case and sorted.
pub fn cpic_genes() -> Vec<String> {
    let set: std::collections::BTreeSet<String> = CPIC_PAIRS
        .values()
        .flat_map(|d| d.genes.iter().map(|g| g.to_uppercase()))
        .collect();
    set.into_iter().collect()
}

/// The genes CPIC ties to a drug, by the drug's CPIC name (`atorvastatin`).
pub fn genes_for_drug_name(name: &str) -> Vec<String> {
    let name = name.trim().to_lowercase();
    CPIC_PAIRS
        .values()
        .find(|d| d.name.as_deref().is_some_and(|n| n.to_lowercase() == name))
        .map(|d| d.genes.iter().map(|g| g.to_uppercase()).collect())
        .unwrap_or_default()
}

/// One row per CPIC gene (the snapshot's, the coverage map's `cpic` panel, and any other gene with a
/// PGx or HLA finding), alphabetical: the call, or why there is none (`not_assessed` with the
/// coverage state and reason, or `not_in_coverage_map`; `withheld` for a hidden PGx or HLA call), whether it is stale, and the
/// current medicines it touches. A `<GENE>-SV` coverage target is that gene's structural variants:
/// it is no box of its own and goes out as the gene's `sv_coverage`. `meds` is gene -> medicines from
/// the person's records; None when the reader may not see records.
pub fn pgx_grid(found: &Findings, meds: Option<&BTreeMap<String, Vec<Value>>>) -> Vec<Value> {
    let upper = |v: &Value| v.as_str().unwrap_or_default().to_uppercase();
    let calls: Vec<&Value> = found
        .findings
        .iter()
        .filter(|f| f["category"] == "pgx" || f["category"] == "hla")
        .collect();
    let mut genes = cpic_genes();
    let cpic_panel = found
        .coverage
        .iter()
        .filter(|c| c["scope"] == "gene" && c["panel"] == "cpic" && !upper(&c["target"]).ends_with("-SV"))
        .map(|c| &c["target"]);
    for g in calls.iter().map(|f| &f["gene"]).chain(cpic_panel).map(upper) {
        if !g.is_empty() && !genes.contains(&g) {
            genes.push(g);
        }
    }
    genes.sort();
    genes
        .into_iter()
        .map(|gene| {
            let rows: Vec<&&Value> = calls.iter().filter(|f| upper(&f["gene"]) == gene).collect();
            let hits: Vec<&&Value> = rows
                .iter()
                .copied()
                .filter(|f| !is_unread(f["call_state"].as_str()))
                .collect();
            let cov = found.coverage.iter().find(|c| upper(&c["target"]) == gene);
            let coverage = match cov {
                Some(c) => json!({"state": c["state"], "reason": c["reason"]}),
                None => json!({"state": "not_assessed", "reason": "not_in_coverage_map"}),
            };
            let sv = format!("{gene}-SV");
            let sv_coverage = found
                .coverage
                .iter()
                .find(|c| upper(&c["target"]) == sv)
                .map_or(Value::Null, |c| json!({"state": c["state"], "reason": c["reason"]}));
            let meds = meds.map_or(Value::Null, |m| json!(m.get(&gene).cloned().unwrap_or_default()));
            let mut row = json!({
                "gene": crate::schema::hgnc_case(&gene), "status": "", "diplotype": null, "phenotype": null,
                "activity_score": null, "call_state": null, "markers": [], "evidence": null, "confidence": null, "actionable": false,
                "stale": null, "coverage": coverage, "sv_coverage": sv_coverage, "meds": meds, "fact_ids": [],
                "src": null,
            });
            let status = if let Some(first) = hits.iter().find(|f| f["category"] == "pgx").or(hits.first()) {
                for k in [
                    "diplotype",
                    "phenotype",
                    "activity_score",
                    "call_state",
                    "evidence",
                    "confidence",
                    "stale",
                    "src",
                ] {
                    row[k] = first[k].clone();
                }
                if first["category"] == "hla" && first["diplotype"].is_null() {
                    row["diplotype"] = first["value"]["alleles"].as_array().map_or(Value::Null, |a| {
                        json!(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("/"))
                    });
                }
                let markers: Vec<&&&Value> = hits
                    .iter()
                    .filter(|f| f["category"] == "hla" && f["value"]["marker"].is_string())
                    .collect();
                row["markers"] = json!(
                    markers
                        .iter()
                        .map(|f| json!({"marker": f["value"]["marker"], "present": f["value"]["present"]}))
                        .collect::<Vec<_>>()
                );
                // the box shows every marker: it is stale when the call or any marker it shows is
                if row["stale"].is_null()
                    && let Some(s) = markers.iter().map(|f| &f["stale"]).find(|s| !s.is_null())
                {
                    row["stale"] = s.clone();
                }
                row["actionable"] = json!(hits.iter().any(|f| actionable_call(f)));
                row["fact_ids"] = json!(hits.iter().map(|f| f["id"].clone()).collect::<Vec<_>>());
                "found"
            } else if found.withheld_genes.contains(&gene) {
                row["coverage"] = Value::Null;
                "withheld"
            } else {
                // whatever the coverage says: `coverage` beside it tells how far the gene was read, and
                // `call_state` why a row the file holds for it is no call
                row["call_state"] = rows.first().map_or(Value::Null, |f| f["call_state"].clone());
                "not_assessed"
            };
            row["status"] = json!(status);
            row
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_of_is_the_end_of_the_day() {
        let b = as_of_bound(NaiveDate::from_ymd_opt(2026, 10, 2));
        assert!(py_isoformat_utc(&b.unwrap_or_default()).starts_with("2026-10-02T23:59:59"));
    }

    #[test]
    fn the_guideline_genes_hold_every_snapshot_gene() {
        let snapshot = cpic_genes();
        assert!(!snapshot.is_empty());
        for g in snapshot {
            assert!(CPIC_GUIDELINE_GENES.contains(&g.as_str()), "{g}");
        }
    }

    #[test]
    fn cpic_pairs_load() {
        let (name, genes) = drug_genes("RxNorm:32968");
        assert_eq!(name.as_deref(), Some("clopidogrel"));
        assert!(genes.iter().any(|g| g == "CYP2C19"));
    }

    fn row_of(category: &str, fact: Value) -> FindingRow {
        FindingRow {
            id: Uuid::nil(),
            dataset_id: Uuid::nil(),
            fact_id: "f_1".into(),
            category: category.into(),
            gene: None,
            rsid: None,
            hgvs: None,
            diplotype: None,
            phenotype: None,
            activity_score: None,
            zygosity: None,
            evidence: "E1".into(),
            confidence: "high".into(),
            call_state: None,
            verification_status: "unverified".into(),
            sensitive: false,
            adult_onset: false,
            carrier: false,
            status: "current".into(),
            src_id: "src_1".into(),
            fact: Json(fact),
            assay: "wgs".into(),
            owngenome_version: "0.8.2".into(),
            db_versions: Json(json!({})),
            sample_id: "S1".into(),
            imported_at: DateTime::<Utc>::default(),
            subject: Json(json!({})),
            qc: Json(json!({})),
            unknown_phase: false,
            n_sources: 1,
            guidance_cpic_version: None,
            guidance_src: None,
        }
    }

    /// The value of a refused score as it goes out, with one entry of its file changed.
    fn refused_with(key: &str, v: &Value) -> Value {
        let mut value = json!({"pgs_id": "PGS000018", "condition": "coronary artery disease",
            "trait": "synthetic trait", "reference": "HGDP+1kGP", "most_similar_pop": "EUR",
            "evaluated_in": ["EAS", "NR"], "effect_evaluated_in": ["EAS"], "matched_pct": 97.2, "effect_matched_pct": 66.5});
        value[key] = v.clone();
        let out = finding_out(&row_of("prs", json!({"category": "prs", "value": value})));
        assert_eq!(out["prs"]["status"], "not_interpretable", "{key} {v}");
        out["value"].clone()
    }

    /// A known key can carry the position too, in a form it never has: such an entry stays out, and the others stay.
    #[test]
    fn a_refused_score_keeps_a_key_only_in_its_own_form() {
        let whole = refused_with("matched_pct", &json!(97.2));
        assert_eq!(whole.as_object().map(Map::len), Some(9), "{whole}");
        let (object, list) = (json!({"percentile": 86.4}), json!([86.4]));
        let long = json!("x".repeat(PRS_TEXT_CHARS + 1));
        let text = json!("rank 86.4");
        let wrong = |key: &str| match key {
            "condition" | "trait" | "reference" => vec![json!(86.4), json!(["rank 86.4"]), long.clone()],
            "evaluated_in" | "effect_evaluated_in" => {
                vec![
                    json!("EAS"),
                    text.clone(),
                    json!(["EAS", "rank 86.4"]),
                    json!(["EAS", {"rank": 86.4}]),
                ]
            }
            "most_similar_pop" => vec![
                text.clone(),
                json!(["reference"]),
                json!("eur"),
                json!("EURO"),
                json!(86.4),
            ],
            "pgs_id" => vec![text.clone(), json!("PGS000018 rank 86.4"), json!(86.4)],
            _ => vec![text.clone(), json!("97.2")],
        };
        for key in whole.as_object().into_iter().flat_map(Map::keys) {
            for v in wrong(key).iter().chain([&object, &list, &Value::Null]) {
                let mut rest = whole.clone();
                if let Some(m) = rest.as_object_mut() {
                    m.shift_remove(key);
                }
                assert_eq!(refused_with(key, v), rest, "{key} {v}");
            }
        }
        // the longest name still stays
        let name = json!("é".repeat(PRS_TEXT_CHARS));
        assert_eq!(refused_with("reference", &name)["reference"], name);
    }

    /// The condition a refused score is about keeps its name and codes, and nothing beside them.
    #[test]
    fn a_refused_score_keeps_only_the_name_and_codes_of_its_condition() {
        let known = json!({"name": "coronary artery disease", "mondo": "MONDO:0005010", "inheritance": "complex"});
        let mut condition = known.clone();
        condition["rank"] = json!(86.4);
        condition["note"] = json!("rank 86.4");
        let said = |matched: f64| {
            let value = json!({"pgs_id": "PGS000018", "matched_pct": matched, "most_similar_pop": "EUR",
                "evaluated_in": ["EUR"]});
            let out = finding_out(&row_of(
                "prs",
                json!({"category": "prs", "value": value, "condition": condition}),
            ));
            out["condition"].clone()
        };
        assert_eq!(said(70.5), known);
        assert_eq!(said(97.2), condition);
    }

    /// The name of that condition has the limit of the name in the value; its codes stay without it.
    #[test]
    fn a_refused_score_keeps_the_name_of_its_condition_only_up_to_the_limit() {
        let codes = json!({"mondo": "MONDO:0005010", "inheritance": "complex"});
        for (matched, chars, stays) in [(70.5, 200, true), (70.5, 201, false), (97.2, 201, true)] {
            let mut condition = codes.clone();
            condition["name"] = json!("é".repeat(chars));
            let value = json!({"pgs_id": "PGS000018", "matched_pct": matched, "most_similar_pop": "EUR",
                "evaluated_in": ["EUR"]});
            let out = finding_out(&row_of(
                "prs",
                json!({"category": "prs", "value": value, "condition": condition}),
            ));
            let expected = if stays { &condition } else { &codes };
            assert_eq!(&out["condition"], expected, "{matched} {chars}");
        }
    }

    #[test]
    fn a_drug_two_guidelines_cover_is_named_once() {
        let fact = json!({"id": "f_1", "category": "pgx", "gene": "CYP3A5",
        "drug_guidance": [
            {"drug": "tacrolimus", "source": "CPIC", "level": "Strong"},
            {"drug": "tacrolimus", "source": "DPWG", "level": "Unspecified"},
            {"drug": "voriconazole", "source": "DPWG", "level": "Unspecified"}
        ]});
        let row = FindingRow {
            gene: Some("CYP3A5".into()),
            diplotype: Some("*1/*1".into()),
            phenotype: Some("Normal Metabolizer".into()),
            ..row_of("pgx", fact)
        };
        let out = finding_out(&row);
        assert_eq!(out["drugs"], json!(["tacrolimus", "voriconazole"]));
        // Each guideline's own row stays: the two sources say different things.
        assert_eq!(out["drug_guidance"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn two_datasets_with_the_same_gap_note_it_once() {
        let ds = |assay: &str| DatasetRow {
            id: Uuid::nil(),
            sample_id: "S1".into(),
            assay: assay.into(),
            build: "GRCh38".into(),
            owngenome_version: "0.8.2".into(),
            db_versions: Json(json!({})),
            src_id: "src_1".into(),
            imported_at: DateTime::<Utc>::default(),
            assay_detail: Json(json!({})),
            producer: Json(json!({})),
            vcf: None,
            tbi: None,
            gvcf: None,
            gvcf_tbi: None,
            sites: None,
            sites_tbi: None,
            files: Json(json!([])),
            inputs: Json(json!([])),
        };
        let notes = dataset_notes(&[ds("wgs"), ds("wgs"), ds("chip"), ds("chip_imputed")]);
        let codes: Vec<(&str, &str)> = notes.iter().map(|(c, a, _)| (*c, a.as_str())).collect();
        assert_eq!(
            codes,
            [
                ("no_vcf", "wgs"),
                ("no_vcf", "chip"),
                ("chip_unconfirmed", "chip"),
                ("no_vcf", "chip_imputed"),
                ("no_cram", "")
            ]
        );
        let texts: HashSet<&str> = notes.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(texts.len(), notes.len(), "every line differs: {notes:?}");
    }

    #[test]
    fn rounding() {
        assert_eq!(round4(0.9990000128746033), 0.999);
        assert_eq!(round4(0.81), 0.81);
    }
}
