//! Lane D: genome (`genome/`, genomics.md). OwnHealth ingests OwnGenome's
//! `ownhealth.genome-facts/v1`; it never calls variants itself. Imports facts files (schema in
//! `data/genome/`, read unchanged), lists findings behind the gate, and reads
//! the uploaded .vcf.gz/.tbi with noodles for `lookup_variant`. Job kind `import.genome_facts`, demo
//! hook `genome` (order 400). The constants are final.

pub mod carrier;
pub mod clinvar;
pub mod clinvar_fetch;
pub mod couple;
mod extents;
pub mod findings;
pub mod ingest;
pub mod lookup;
pub mod pgx_result;
pub mod schema;
pub mod sensitive;
pub mod synthetic;
pub mod vcf;
pub mod withdrawal;

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use futures::future::BoxFuture;
use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::demo::{self, DemoContext};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::jobs::{self, Job, JobContext, JobError};
use ownhealth_core::{Error, Result};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

pub use findings::{Findings, gate_for, withheld_reason};
pub use lookup::{GenomeQueryError, RefSite, load_ref_sites};
pub use schema::{ChipSites, fact_id};

/// Runs file work (hashing, tabix reads) on a blocking thread, off the runtime HTTP and MCP share.
pub(crate) async fn blocking<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(std::io::Error::other)?
}

pub const FACTS_SCHEMA: &str = "ownhealth.genome-facts/v1";
/// Exactly five values, everywhere (mcp.md 5.5). A contract test rejects any other.
pub const CALL_STATES: [&str; 5] = ["ref", "alt", "no_call", "not_on_array", "not_covered"];
/// Missing states are allowed for older imports.
pub fn is_unread(call_state: Option<&str>) -> bool {
    matches!(call_state, Some("no_call" | "not_on_array" | "not_covered"))
}

/// Older imports without cited sites can lack a stored state. Only the
/// phenytoin lookup needs this fallback for its CYP2C9 partner.
pub fn unread_cyp2c9(stored: Option<&str>, value: &Value) -> bool {
    is_unread(stored.or_else(|| value["call_state"].as_str()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlaMarker {
    pub canonical: String,
    pub exact: bool,
    resolved: bool,
}

/// One allele, including a family such as B*07 or an unexpressed allele.
/// These can exclude a different marker without establishing a result.
fn read_part(gene: &str, raw: &str) -> Option<HlaMarker> {
    let gene = gene.trim().to_ascii_uppercase();
    let raw = raw.trim().to_ascii_uppercase();
    let locus = gene.strip_prefix("HLA-")?;
    let allele = match raw.split_once('*') {
        None => raw.as_str(),
        Some((prefix, allele)) if prefix.is_empty() || prefix.trim_end() == locus || prefix.trim_end() == gene => {
            allele
        }
        _ => return None,
    };
    let digits = allele
        .strip_suffix(['G', 'P', 'L', 'S', 'C', 'A', 'Q', 'N'])
        .unwrap_or(allele);
    let fields: Vec<_> = digits.split(':').take(5).collect();
    // A four-digit first field can be an old compact spelling (B*5801).
    if fields.len() > 4
        || fields[0].len() > 3
        || fields
            .iter()
            .any(|f| f.len() < 2 || (f.len() > 2 && f.starts_with('0')) || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(HlaMarker {
        canonical: format!("{gene}*{}", fields[..fields.len().min(2)].join(":")),
        exact: fields.len() == 2 && digits == allele,
        resolved: fields.len() >= 2 && !allele.ends_with('N'),
    })
}

pub fn normalize_hla_marker(gene: &str, raw: &str) -> Option<HlaMarker> {
    read_part(gene, raw).filter(|p| p.resolved)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Different,
    Possible,
    Matches,
}

/// A list excludes a marker only when every part is certainly different.
fn parts(gene: &str, target: &str, text: Option<&str>) -> Part {
    let classify = |word: &str| {
        let Some(p) = read_part(gene, word) else {
            return Part::Possible;
        };
        if p.resolved && p.canonical == target {
            Part::Matches
        } else if p.canonical == target || target.strip_prefix(&p.canonical).is_some_and(|s| s.starts_with(':')) {
            Part::Possible
        } else {
            Part::Different
        }
    };
    text.unwrap_or_default()
        .split(['/', ',', ';', '+', '|'])
        .map(|item| {
            let mut words = item.split_whitespace().peekable();
            let mut result = None;
            while let Some(word) = words.next() {
                // A separated gene and star are one allele, e.g. HLA-B *07:02.
                let allele =
                    if word.eq_ignore_ascii_case(gene) || word.eq_ignore_ascii_case(gene.trim_start_matches("HLA-")) {
                        words.next_if(|s| s.starts_with('*')).unwrap_or(word)
                    } else {
                        word
                    };
                result = result.max(Some(classify(allele)));
            }
            result.unwrap_or(Part::Possible)
        })
        .max()
        .unwrap_or(Part::Possible)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HlaEvidence {
    Positive,
    Negative,
    Different,
    NoCall,
    Ambiguous,
}

/// CPIC can name the marker without its gene. Only an exact positive
/// statement supplies a call. Other positive claims can still rule out absence.
fn phenotype_claim(gene: &str, target: &str, text: Option<&str>) -> HlaEvidence {
    use HlaEvidence::{Ambiguous, Different, Negative, NoCall, Positive};
    let label = text
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let matches = |name: &str| normalize_hla_marker(gene, name).is_some_and(|m| m.canonical == target);
    if label == "negative" || label.strip_suffix(" negative").is_some_and(matches) {
        return Negative;
    }
    if label.strip_suffix(" positive").is_some_and(matches) {
        return Positive;
    }
    if !label.split(|c: char| !c.is_alphanumeric()).any(|w| w == "positive") {
        return NoCall;
    }
    let rest = label
        .split_whitespace()
        .filter(|&w| w != "positive")
        .collect::<Vec<_>>()
        .join(" ");
    if parts(gene, target, Some(&rest)) == Part::Different {
        Different
    } else {
        Ambiguous
    }
}

/// Read one visible row against one drug marker. A typing can contradict a
/// negative, but it never creates a marker call on its own.
pub fn hla_evidence(
    gene: &str,
    target: &str,
    value: &Value,
    stored: Option<&str>,
    phenotype: Option<&str>,
    diplotype: Option<&str>,
) -> HlaEvidence {
    use HlaEvidence::{Ambiguous, Different, Negative, NoCall, Positive};
    let read = |v: &Value| parts(gene, target, v.as_str());
    let field = |key: &str| value.get(key).filter(|v| !v.is_null());
    let alleles = field("alleles").and_then(|v| match v {
        Value::Array(a) => a.iter().map(read).max(),
        _ => Some(read(v)),
    });
    let typed_pair = field("diplotype")
        .map(read)
        .or_else(|| diplotype.map(|d| parts(gene, target, Some(d))));
    let typing = [alleles, typed_pair, field("haplotype").map(read)];
    let possible = typing.iter().flatten().any(|p| *p != Part::Different);
    let named = value.get("marker");
    let marker = named
        .and_then(Value::as_str)
        .and_then(|m| normalize_hla_marker(gene, m));
    let own = marker.as_ref().is_some_and(|m| m.canonical == target);
    let phenotype = phenotype.or_else(|| value["phenotype"].as_str());
    let claim = if phenotype.is_some_and(|p| p.trim().eq_ignore_ascii_case("positive")) {
        // A bare positive can exclude another marker only if the named call
        // is consistent. The second read always has own == true.
        if own {
            Positive
        } else if marker
            .as_ref()
            .is_some_and(|m| hla_evidence(gene, &m.canonical, value, stored, phenotype, diplotype) == Positive)
        {
            Different
        } else {
            Ambiguous
        }
    } else {
        phenotype_claim(gene, target, phenotype)
    };
    let positive = claim == Positive;
    if claim == Ambiguous && !(own && value["present"] == true) {
        return Ambiguous;
    }
    if !own && !positive {
        if possible || named.is_some_and(|v| read(v) != Part::Different) {
            return Ambiguous;
        }
        if named.is_some() || claim == Different || typing.iter().any(Option::is_some) {
            return Different;
        }
    }
    let embedded = value["call_state"].as_str();
    let states = [stored, embedded];
    if field("present").is_some_and(|p| !p.is_boolean())
        || value.get("call_state").is_some_and(|s| !s.is_string())
        || states.iter().flatten().any(|s| !CALL_STATES.contains(s))
    {
        return Ambiguous;
    }
    if states.into_iter().any(is_unread) {
        return if !possible
            && matches!(claim, NoCall | Negative | Different)
            && value["present"] != true
            && !states.contains(&Some("alt"))
        {
            NoCall
        } else {
            Ambiguous
        };
    }
    if !own && !positive {
        return Ambiguous;
    }
    if positive || value["present"] == true || states.contains(&Some("alt")) {
        if value["present"] == false
            || states.contains(&Some("ref"))
            || (named.is_some() && !own)
            || typing.contains(&Some(Part::Different))
            || claim == Negative
        {
            return Ambiguous;
        }
        return Positive;
    }
    if !possible && marker.is_some_and(|m| m.exact) && (value["present"] == false || states.contains(&Some("ref"))) {
        Negative
    } else {
        Ambiguous
    }
}

fn hla_marker_result(gene: &str, value: &Value, stored: Option<&str>) -> Option<(String, bool)> {
    let m = normalize_hla_marker(gene, value["marker"].as_str()?)?;
    let present = match hla_evidence(gene, &m.canonical, value, stored, None, None) {
        HlaEvidence::Positive => true,
        HlaEvidence::Negative => false,
        _ => return None,
    };
    Some((m.canonical, present))
}

/// The marker that the phenotype of a row without one names, as in "*58:01 positive", when the row is certainly a
/// positive call for it.
fn hla_positive_by_phenotype(
    gene: &str,
    value: &Value,
    stored: Option<&str>,
    phenotype: Option<&str>,
    diplotype: Option<&str>,
) -> Option<String> {
    if !value["marker"].is_null() {
        return None;
    }
    let label = phenotype.or_else(|| value["phenotype"].as_str()).unwrap_or_default();
    let label = label.trim().to_ascii_lowercase();
    let m = normalize_hla_marker(gene, label.strip_suffix(" positive")?)?;
    let evidence = hla_evidence(gene, &m.canonical, value, stored, phenotype, diplotype);
    (evidence == HlaEvidence::Positive).then_some(m.canonical)
}

/// Whether the phenotype of a guidance entry fits the call for `marker`. An entry without one, or with a bare
/// "positive" or "negative", speaks of the marker of its own fact.
pub fn hla_label_fits(marker: &str, positive: bool, label: Option<&str>) -> bool {
    let Some(label) = label else { return true };
    if label.trim().eq_ignore_ascii_case("positive") {
        return positive;
    }
    let gene = marker.split('*').next().unwrap_or_default();
    match phenotype_claim(gene, marker, Some(label)) {
        HlaEvidence::Positive => positive,
        HlaEvidence::Negative => !positive,
        _ => false,
    }
}

/// What the visible rows of a gene say of one HLA marker.
#[derive(Debug, Clone, Copy, Default)]
pub struct HlaCall<'a> {
    /// The row that answers. A positive one when there is any.
    pub row: Option<&'a Value>,
    pub positive: bool,
    pub negative: bool,
    pub ambiguous: bool,
    pub unknown: bool,
}

/// Decide one marker across all visible sources: the one rule of the drug check, the gene grid, the medication
/// badge and the doctor summary. Rank only within a result, breaking equal-confidence ties by the sample id of the
/// file, as the findings list does: a source id ends at random, so it only separates the rows of one file.
pub fn hla_call<'a>(rows: impl IntoIterator<Item = &'a Value>, gene: &str, marker: &str) -> HlaCall<'a> {
    let mut call = HlaCall::default();
    let mut best = None;
    for row in rows
        .into_iter()
        .filter(|r| r["gene"] == gene && matches!(r["category"].as_str(), Some("hla" | "pgx")))
    {
        let positive = match hla_evidence(
            gene,
            marker,
            &row["value"],
            row["call_state"].as_str(),
            row["phenotype"].as_str(),
            row["diplotype"].as_str(),
        ) {
            HlaEvidence::Different => continue,
            HlaEvidence::NoCall => {
                call.unknown = true;
                continue;
            }
            HlaEvidence::Ambiguous => {
                call.ambiguous = true;
                continue;
            }
            HlaEvidence::Positive => true,
            HlaEvidence::Negative => false,
        };
        call.positive |= positive;
        call.negative |= !positive;
        let confidence = row["confidence"].as_str().unwrap_or_default();
        if !positive && !matches!(confidence, "high" | "medium") {
            continue;
        }
        let rank = CONFIDENCE.iter().position(|&c| c == confidence).unwrap_or(usize::MAX);
        let id = row["fact_id"].as_str().or_else(|| row["id"].as_str());
        // the drug check names the sample at the top of its row, a finding under its source
        let sample = row["sample_id"]
            .as_str()
            .or_else(|| row["source"]["sample_id"].as_str());
        let key = (!positive, rank, sample, row["src"].as_str(), id);
        if best.is_none_or(|old| key < old) {
            best = Some(key);
            call.row = Some(row);
        }
    }
    if call.ambiguous && !call.positive {
        call.row = None;
    }
    call
}

/// The rows that say a marker is absent: when another one is positive, the files disagree.
pub fn hla_negatives<'a>(rows: &'a [Value], gene: &str, marker: &str) -> impl Iterator<Item = &'a Value> {
    rows.iter().filter(move |r| hla_call([*r], gene, marker).negative)
}

/// The positive markers of the HLA genes in `rows`, in order, each with its call. A marker counts when a row names
/// it, in `value.marker` or in a phenotype such as "*58:01 positive". A marker about a disease and no medicine
/// (HLA-B*27:05) is none of them: it changes no drug guidance.
pub fn hla_positives(rows: &[Value]) -> Vec<(String, HlaCall<'_>)> {
    let mut named: BTreeSet<(&str, String)> = BTreeSet::new();
    for r in rows {
        let Some(gene) = r["gene"].as_str().filter(|g| g.starts_with("HLA-")) else {
            continue;
        };
        let label = r["phenotype"].as_str().or_else(|| r["value"]["phenotype"].as_str());
        let label = label.unwrap_or_default().trim().to_ascii_lowercase();
        for name in [r["value"]["marker"].as_str(), label.strip_suffix(" positive")]
            .into_iter()
            .flatten()
        {
            named.extend(normalize_hla_marker(gene, name).map(|m| (gene, m.canonical)));
        }
    }
    named
        .into_iter()
        .filter_map(|(gene, marker)| {
            let call = hla_call(rows, gene, &marker);
            let for_a_drug = |r: &Value| findings::for_a_drug(r) && hla_call([r], gene, &marker).positive;
            (call.positive && rows.iter().any(for_a_drug)).then_some((marker, call))
        })
        .collect()
}

pub const CATEGORIES: [&str; 9] = [
    "pgx",
    "monogenic_pathogenic",
    "acmg_sf",
    "carrier",
    "hla",
    "trait",
    "risk_marker",
    "prs",
    "ancestry",
];
pub const EVIDENCE: [&str; 4] = ["E1", "E2", "E3", "E4"];
pub const CONFIDENCE: [&str; 4] = ["high", "medium", "low", "unconfirmed"];
pub const NOTICE: &str = "Information for personal records, not a diagnosis.";

/// What a caller may see of a profile's genome on one surface (`genome/model.py` `Gate`).
///
/// `sensitive` is Python's `include_sensitive` (the surface's switch on and read:sensitive, plus
/// read:genome for agents) and `minor` the minor rule; those two decide everything. `surface`
/// ("ui" or "agents"), `genome` and `raw` (read:genome, read:genome_raw) say how `gate_for` built it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Gate {
    pub surface: String,
    pub genome: bool,
    pub raw: bool,
    pub sensitive: bool,
    pub minor: bool,
    /// Set by a lookup alone, for one catalogued drug-response site: the minor flank of the carrier-panel
    /// genes does not count there. Those genes and the sensitive genes with their flank still do.
    pub(crate) at_pgx_site: bool,
}

impl Gate {
    /// Python's `Gate(include_sensitive=..., minor=...)`.
    pub fn new(include_sensitive: bool, minor: bool) -> Gate {
        Gate {
            sensitive: include_sensitive,
            minor,
            ..Gate::default()
        }
    }
}

/// JSON Schema errors plus the importer's own rules for a genome-facts document; empty when valid.
/// An unknown `schema` version gives one clear error and nothing else. The chip's site list is not
/// on hand here; `schema::validate_facts` takes one.
pub fn validate_facts(doc: &Value) -> Result<Vec<String>> {
    Ok(schema::validate_facts(doc, ChipSites::Missing))
}

/// Import a stored genome-facts.json; `attachments`: uploaded file name -> blob sha256 (the .vcf.gz
/// and .tbi). An invalid file or a raw file whose sha256 differs is `Error::Invalid` (Python's
/// GenomeImportError) and nothing is written once the caller rolls back.
pub async fn import_genome_facts(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    attachments: &[(String, String)],
    actor_user: Option<Uuid>,
) -> Result<ImportSummary> {
    ingest::import(conn, blobs, document_id, attachments, actor_user, None).await
}

#[derive(Debug, Clone, Default)]
pub struct FindingsQuery<'a> {
    pub category: Option<&'a str>,
    pub gene: Option<&'a str>,
    /// Default E2.
    pub min_evidence: Option<&'a str>,
    /// The day rules and evidence are judged on.
    pub as_of: Option<NaiveDate>,
    /// The instant the store is read as of: a dataset imported after it is not yet on file. None reads
    /// it as of the end of the `as_of` day.
    pub known_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Read as every release before #561 did: `withheld_minor` counts what the minor rule keeps back, and a
    /// hidden copy of a finding can win over one that shows. Only for the hash in a backup's manifest
    /// (`ownhealth_rules::backup_hash`), never for an answer, a page or a stored state.
    pub for_backup: bool,
}

/// Gated findings with evidence, confidence, call_state and src; coverage first for a gene query.
pub async fn list_findings_typed(
    conn: &mut PgConnection,
    profile_id: Uuid,
    gate: &Gate,
    q: &FindingsQuery<'_>,
) -> Result<Findings> {
    findings::collect_findings(conn, profile_id, gate, q).await
}

/// The `Findings` JSON: findings, not_assessed, withheld_sensitive, withheld_minor, db_versions,
/// assay, coverage, limitations. A bad `min_evidence` or `category` is `Error::Invalid`.
pub async fn list_findings(
    conn: &mut PgConnection,
    profile_id: Uuid,
    gate: &Gate,
    q: &FindingsQuery<'_>,
) -> Result<Value> {
    Ok(serde_json::to_value(
        list_findings_typed(conn, profile_id, gate, q).await?,
    )?)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VariantQuery<'a> {
    pub rsid: Option<&'a str>,
    pub hgvs: Option<&'a str>,
    pub region: Option<&'a str>,
    pub cursor: Option<&'a str>,
}

/// Calls per source with `call_state` always set; sensitive genes return `withheld_sensitive`. The
/// outer error is a core failure; the inner one a query this cannot answer (`code`: rsid_unknown,
/// hgvs_unresolved, region_too_large, bad_input, no_genome).
pub async fn lookup_variant(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    gate: &Gate,
    q: &VariantQuery<'_>,
) -> Result<std::result::Result<Value, GenomeQueryError>> {
    lookup::lookup(conn, blobs, profile_id, gate, q).await
}

/// PGx findings relevant to one drug, each with gene, diplotype, phenotype, activity_score,
/// call_state and src; genes CPIC ties to the drug with no call come back as not_assessed. Used
/// by the drug check (lane E). `findings::pgx_for_drug_with` takes a gene list and a drug name too.
pub async fn pgx_for_drug(
    conn: &mut PgConnection,
    profile_id: Uuid,
    cpic_drug_id: &str,
    as_of: Option<NaiveDate>,
) -> Result<Vec<Value>> {
    findings::pgx_for_drug_with(conn, profile_id, cpic_drug_id, as_of, None, None).await
}

/// True for APOE, the ACMG SF cancer and cardiovascular genes, HTT and other predictive repeat loci.
pub fn is_sensitive_gene(gene: &str) -> bool {
    sensitive::is_sensitive_gene(Some(gene))
}

/// Job `import.genome_facts`: a genome-facts.json uploaded with its .vcf.gz and .tbi. The document row
/// and every fact are written in one transaction; a bad file rolls all of it back and becomes a
/// job_failed review item with the reason.
async fn import_job(ctx: JobContext, job: Job) -> jobs::HandlerResult {
    let sha = job.str("blob_sha256").unwrap_or_default().to_string();
    let filename = job.str("filename").map(str::to_string);
    let household_id = job.uuid("household_id")?;
    let profile_id = job.uuid("profile_id")?;
    let owner = BlobOwner::Profile(profile_id);
    if !ctx.blobs.exists(owner, &sha) {
        return Err(JobError::permanent(format!(
            "{}: the uploaded file is not in the blob store",
            filename.as_deref().unwrap_or("None")
        )));
    }
    let attachments: Vec<(String, String)> = job
        .payload
        .get("files")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let size = ctx.blobs.size(owner, &sha).map_err(Error::from)? as i64;
    let mut tx = ctx.pool.begin().await?;
    let doc = NewDocument {
        filename: filename.as_deref(),
        doc_type: Some("genomics"),
        ..NewDocument::upload(household_id, Some(profile_id), &sha, "application/json", size)
    };
    let r = create_document(&mut tx, &doc).await?;
    let summary = match import_genome_facts(&mut tx, &ctx.blobs, r.id, &attachments, None).await {
        Ok(s) => s,
        Err(Error::Invalid(msg)) => return Err(JobError::permanent(msg)),
        Err(e) => return Err(e.into()),
    };
    tx.commit().await?;
    Ok(Some(summary.to_value()))
}

fn import_job_handler(ctx: JobContext, job: Job) -> BoxFuture<'static, jobs::HandlerResult> {
    Box::pin(import_job(ctx, job))
}

/// "ingested 2026-10-02" in the mockup.
fn demo_imported_at() -> Option<DateTime<Utc>> {
    Utc.with_ymd_and_hms(2026, 10, 2, 8, 0, 0).single()
}

/// Demo genome data: Alex's WGS facts with a calls VCF and gVCF, Sam's facts for the codeine
/// example, and Lucía's facts to show the minor rule. All synthetic.
async fn demo_seed(conn: &mut PgConnection, ctx: &mut DemoContext) -> Result<()> {
    let raw = synthetic::alex_raw_files()?;
    let (alex, attachments) = synthetic::with_files(
        &synthetic::alex_facts(),
        &ctx.blobs,
        BlobOwner::Profile(ctx.family.profile("alex")),
        &raw,
    )?;
    let people = [
        ("alex", alex, attachments),
        ("sam", synthetic::sam_facts(), Vec::new()),
        ("lucia", synthetic::lucia_facts(), Vec::new()),
    ];
    let mut ids = Vec::new();
    for (slug, doc, att) in &people {
        let profile = ctx.family.profile(slug);
        ids.push(profile);
        let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default();
        synthetic::seed_genome(
            &mut *conn,
            &ctx.blobs,
            ctx.family.household_id,
            profile,
            doc,
            att,
            &format!("{sample}_genome_facts.json"),
            demo_imported_at(),
        )
        .await?;
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "select p.slug, f.gene, f.src_id from genome_finding f join profile p on p.id = f.profile_id \
         where f.profile_id = any($1) and f.gene is not null",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (slug, gene, src) in rows {
        ctx.src_ids
            .insert(format!("{slug}_genome_{}", gene.to_lowercase().replace('-', "_")), src);
    }
    let alex_src: String = sqlx::query_scalar("select src_id from genome_dataset where profile_id = $1")
        .bind(ctx.family.profile("alex"))
        .fetch_one(&mut *conn)
        .await?;
    ctx.src_ids.insert("alex_genome".into(), alex_src);
    Ok(())
}

fn demo_hook<'c>(conn: &'c mut PgConnection, ctx: &'c mut DemoContext) -> BoxFuture<'c, Result<()>> {
    Box::pin(demo_seed(conn, ctx))
}

/// Register lane D's job handler (`import.genome_facts`), demo hook (`genome`, order 400) and the
/// weekly ClinVar poller (`clinvar_fetch`).
/// Python has no accept handler for `genome_reinterpretation` items, so neither does this.
pub fn register() {
    jobs::register_handler("import.genome_facts", import_job_handler);
    demo::register_demo_hook("genome", 400, demo_hook);
    clinvar_fetch::register();
}

#[cfg(test)]
mod marker_tests {
    use super::{hla_marker_result, normalize_hla_marker};
    use serde_json::json;

    #[test]
    fn an_hla_marker_is_found_absent_or_not_known() {
        for (mut value, call_state, want) in [
            (json!({"present": true}), None, Some(true)),
            (json!({"present": false}), None, Some(false)),
            (json!({"present": false}), Some("ref"), Some(false)),
            (json!({"present": false}), Some("alt"), None),
            (json!({"present": false, "call_state":"alt"}), None, None),
            (json!({}), Some("alt"), Some(true)),
            (json!({}), Some("ref"), Some(false)),
            (json!({}), None, None),
            (json!({"present": false}), Some("no_call"), None),
            (json!({"present": false, "call_state": "unknown"}), None, None),
        ] {
            value["marker"] = json!("HLA-B*58:01");
            assert_eq!(
                hla_marker_result("HLA-B", &value, call_state).map(|(_, p)| p),
                want,
                "{value} {call_state:?}"
            );
        }
    }

    #[test]
    fn hla_marker_spelling_and_resolution_follow_two_field_rules() {
        for (raw, want_canon, want_exact) in [
            ("HLA-B*58:01", "HLA-B*58:01", true),
            ("B*58:01", "HLA-B*58:01", true),
            ("hla-b*58:01", "HLA-B*58:01", true),
            ("HLA-B*58:01:01", "HLA-B*58:01", false),
            ("b*58:01:01:01", "HLA-B*58:01", false),
        ] {
            let parsed = normalize_hla_marker("HLA-B", raw);
            assert_eq!(
                parsed.as_ref().map(|p| (p.canonical.as_str(), p.exact)),
                Some((want_canon, want_exact)),
                "{raw}"
            );
        }
        for bad in ["B*58", "HLA-B*58", "HLA-B*58:", "HLA-A*31:01", ""] {
            assert_eq!(normalize_hla_marker("HLA-B", bad), None, "{bad}");
        }
        assert_eq!(
            hla_marker_result("HLA-B", &json!({"marker": "HLA-B*58:01:01", "present": true}), None),
            Some(("HLA-B*58:01".into(), true))
        );
        assert_eq!(
            hla_marker_result("HLA-B", &json!({"marker": "HLA-B*58:01:01", "present": false}), None),
            None
        );
        assert_eq!(
            hla_marker_result("HLA-B", &json!({"marker": "B*58", "present": false}), None),
            None
        );
    }

    #[test]
    fn of_two_equal_rows_the_first_sample_id_answers() {
        // the source ids sort the other way round, and the drug check names the sample at the top of the row
        for flat in [true, false] {
            let row = |sample: &str, src: &str| {
                let mut r = json!({"id": "f_1", "category": "hla", "gene": "HLA-B", "confidence": "high", "src": src,
                                   "value": {"marker": "HLA-B*58:01", "present": true}});
                if flat {
                    r["sample_id"] = json!(sample);
                } else {
                    r["source"] = json!({"sample_id": sample});
                }
                r
            };
            let (first, second) = (row("S-1", "src_b"), row("S-2", "src_a"));
            for rows in [[&first, &second], [&second, &first]] {
                let call = super::hla_call(rows, "HLA-B", "HLA-B*58:01");
                assert_eq!(call.row.map(|r| &r["src"]), Some(&json!("src_b")), "flat {flat}");
            }
        }
    }
}
