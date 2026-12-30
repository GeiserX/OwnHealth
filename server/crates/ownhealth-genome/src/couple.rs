//! The couple carrier view (genomics.md section 10): two adult partners' carrier facts joined by gene.
//!
//! Each side is one profile's current carrier facts, plus its `monogenic_pathogenic` facts in an
//! autosomal recessive (AR) or X-linked (XL) gene. Inheritance comes from the fact, else from
//! `data/genome/carrier_genes.tsv`. A side without a carrier fact in the gene is, in this order:
//! "a finding in this gene is listed under Findings" (any other current finding there, never read as
//! not detected); "not detected" (a carrier or ACMG SF coverage row of a sequencing source); "not
//! detected, coverage not stated" (a sequencing source with no such row); "not assessed beyond the
//! probed sites" (a chip); "not assessed"; or "no genome data" (no current dataset). A gene named by a
//! structural finding that the dataset's own stored file holds but that was never read (an OwnHealth
//! that predates `structural_facts` skipped it) is "not assessed" with a hint to import the file again,
//! never "not detected"; such a finding withholds the row when a read one would. A
//! current dataset whose stored file is lost or no longer parses may hold such findings in any gene:
//! every gene without a finding on that side reads "not checked" with the same hint, and no figure rests
//! on that side. All of one answer is read from one snapshot (`begin_read`).
//!
//! A 1 in 4 figure is printed only when both sides carry a variant in the same AR gene and both are
//! confirmed: a sequencing assay (WGS, WES, long reads) with a confidence above `unconfirmed`, or a
//! finding marked `confirmed`. A sensitive gene is named only when both gates open sensitive results;
//! otherwise the row reads "a withheld result" with no gene. The route checks access, age and
//! deceased before calling this. Wording and citations live in `data/genome/couple.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use ownhealth_core::blobs::{BlobError, BlobOwner, BlobStore};
use ownhealth_core::{Error, Result};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::findings::{FindingRow, coverage_rows, current_datasets, visible_rows};
use crate::schema::{hgnc_case, stored_id};
use crate::sensitive::is_sensitive_gene;
use crate::{Gate, is_unread};

const COUPLE_JSON: &str = include_str!("../../../../data/genome/couple.json");
const CARRIER_TSV: &str = include_str!("../../../../data/genome/carrier_genes.tsv");
/// Assays that read a whole gene, so a result from them needs no clinical confirmation for the figure.
const SEQUENCING: [&str; 3] = ["wgs", "wes", "long_read"];

struct Data {
    version: String,
    cites: HashMap<String, String>,
    templates: Value,
}

#[allow(clippy::expect_used)]
static DATA: LazyLock<Data> = LazyLock::new(|| {
    // COUPLE_JSON is embedded at build time and covered by the couple tests.
    let doc: Value = serde_json::from_str(COUPLE_JSON).expect("data/genome/couple.json is valid JSON");
    let cites = doc["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["id"].as_str()?.to_string(), r["cite"].as_str()?.to_string())))
        .collect();
    Data {
        version: doc["version"].as_str().unwrap_or_default().to_string(),
        cites,
        templates: doc["templates"].clone(),
    }
});

/// gene (upper case) -> "AR" or "XL", from the carrier panel.
static PANEL_INHERITANCE: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    CARRIER_TSV
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("gene\t"))
        .filter_map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            Some((cols.first()?.to_uppercase(), cols.get(4)?.trim().to_string()))
        })
        .collect()
});

/// The version of the wording file, for the answer's `rules`.
pub fn rules_version() -> &'static str {
    &DATA.version
}

fn cite(id: &str) -> Value {
    DATA.cites.get(id).map_or(Value::Null, |c| json!(c))
}

/// One template in `lang` (a registry language, else the default) with `{name}` filled in.
pub fn text(key: &str, lang: &str, vars: &[(&str, &str)]) -> String {
    let mut s = ownhealth_core::langs::lookup(lang, |l| DATA.templates[key][l].as_str())
        .unwrap_or(key)
        .to_string();
    for (k, v) in vars {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

/// Every key of the wording file, for the wording gate.
pub fn template_keys() -> Vec<String> {
    DATA.templates
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// One side's carrier facts in one gene, merged across its sources.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Carried {
    pub inheritance: String,
    pub condition: Option<String>,
    pub confirmed: bool,
    pub assays: BTreeSet<String>,
    pub zygosity: Option<String>,
    /// Two current facts gave different zygosities (for example het and hom): the zygosity is unknown.
    pub zygosity_conflict: bool,
    /// The distinct variants (VRS id, else position) across the facts: more than one may be two altered
    /// copies of the gene.
    pub variants: BTreeSet<String>,
    pub src: Vec<String>,
    pub fact_ids: Vec<String>,
    pub sensitive: bool,
}

impl Carried {
    /// Fold one more fact's zygosity in. Facts that disagree leave it unknown, so no figure rests on it.
    pub fn merge_zygosity(&mut self, z: Option<&str>) {
        let Some(z) = z else { return };
        match self.zygosity.as_deref() {
            _ if self.zygosity_conflict => {}
            None => self.zygosity = Some(z.to_string()),
            Some(prev) if prev != z => {
                self.zygosity = None;
                self.zygosity_conflict = true;
            }
            Some(_) => {}
        }
    }
}

/// One side's other current findings in one gene (not carrier facts): enough to say they exist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Other {
    pub assays: BTreeSet<String>,
    pub src: Vec<String>,
    pub fact_ids: Vec<String>,
    pub sensitive: bool,
}

/// What one side holds for a gene where it has no finding at all.
#[derive(Debug, Clone, PartialEq)]
pub enum Absent {
    /// A carrier or ACMG SF coverage row says the gene was assessed and nothing was found; `partial`
    /// when only part was callable.
    NotDetected {
        partial: bool,
        assay: String,
    },
    /// A sequencing source with no carrier or ACMG SF coverage row for the gene: nothing found, but how
    /// well the gene was read is not stated.
    NotStated {
        assay: String,
    },
    /// Only a chip covers the gene: it read some positions, not the gene.
    ProbedOnly {
        assay: String,
    },
    NotAssessed,
    /// The dataset's stored file holds a structural finding in the gene that was never read.
    NotRead,
    /// A current dataset's stored file is lost or no longer parses: what it holds is not known.
    Unreadable,
    /// No current dataset at all.
    NoGenome,
}

impl Absent {
    /// Lower is a stronger statement; the strongest source of a side wins.
    fn strength(&self) -> u8 {
        match self {
            Absent::NotDetected { partial: false, .. } => 0,
            Absent::NotDetected { partial: true, .. } => 1,
            Absent::NotStated { .. } => 2,
            Absent::ProbedOnly { .. } => 3,
            Absent::NotAssessed | Absent::NotRead | Absent::Unreadable => 4,
            Absent::NoGenome => 5,
        }
    }
}

/// One side of a row.
#[derive(Debug, Clone, PartialEq)]
pub enum Side<'a> {
    Carrier(&'a Carried),
    /// Another finding in the gene: never read as "not detected".
    Other(&'a Other),
    Absent(Absent),
}

/// Whether a coverage row speaks for carrier status. A sequencing source counts only its carrier and
/// ACMG SF rows (a CPIC row covers the star-allele sites, not the gene); a chip reads probed sites
/// whatever the panel.
pub fn coverage_counts(assay: &str, panel: Option<&str>) -> bool {
    assay.starts_with("chip") || panel.is_some_and(|p| p == "carrier" || p.starts_with("acmg_sf"))
}

/// Everything about one profile the join reads.
#[derive(Debug, Clone, Default)]
pub struct Person {
    pub name: String,
    pub carried: BTreeMap<String, Carried>,
    /// Genes with another current finding (any category) that is not a carrier fact.
    pub other: BTreeMap<String, Other>,
    /// Per current dataset: assay and the gene coverage rows that count (`coverage_counts`), gene upper
    /// case -> state. Empty when the person has no current dataset.
    pub coverage: Vec<(String, HashMap<String, String>)>,
    /// Genes (upper case) of structural findings a current dataset's stored file holds but that were
    /// never read, and whether any of them is sensitive.
    pub unread: BTreeMap<String, bool>,
    /// Genes (upper case) of a variant finding whose site was not read, and that no other source read,
    /// and whether any of them is sensitive.
    pub not_called: BTreeMap<String, bool>,
    /// A current dataset's stored file is lost or no longer parses, so what it left unread cannot be
    /// told: no gene without a finding reads as not detected, and no figure rests on this person.
    pub unreadable: bool,
}

impl Person {
    /// What this person's coverage says about `gene` when no finding names it.
    pub fn absent(&self, gene: &str) -> Absent {
        let mut best = Absent::NoGenome;
        for (assay, genes) in &self.coverage {
            let chip = assay.starts_with("chip");
            // Only a sequencing source can say a gene holds no variant: a variant-only VCF lists what
            // it found and cannot tell an absent variant from an unreported reference call.
            let seq = SEQUENCING.contains(&assay.as_str());
            let here = match (genes.get(gene).map(String::as_str), chip, seq) {
                (Some("assessed"), _, true) => Absent::NotDetected {
                    partial: false,
                    assay: assay.clone(),
                },
                (Some("partial"), _, true) => Absent::NotDetected {
                    partial: true,
                    assay: assay.clone(),
                },
                (Some("assessed" | "partial"), true, _) => Absent::ProbedOnly { assay: assay.clone() },
                (None, _, true) => Absent::NotStated { assay: assay.clone() },
                _ => Absent::NotAssessed,
            };
            if here.strength() < best.strength() {
                best = here;
            }
        }
        best
    }

    fn side(&self, gene: &str) -> Side<'_> {
        match (self.carried.get(gene), self.other.get(gene)) {
            (Some(c), _) => Side::Carrier(c),
            (None, Some(o)) => Side::Other(o),
            (None, None) if self.unreadable => Side::Absent(Absent::Unreadable),
            (None, None) if self.unread.contains_key(gene) => Side::Absent(Absent::NotRead),
            (None, None) => Side::Absent(self.absent(gene)),
        }
    }
}

/// A current, not refuted finding that reads a variant (or a result with no call state).
fn is_present(r: &FindingRow) -> bool {
    r.status == "current" && r.verification_status != "refuted" && matches!(r.call_state.as_deref(), None | Some("alt"))
}

/// The inheritance a fact joins under, or None when it is not a carrier fact for this view. A declared
/// AR or XL wins; with none declared the carrier panel decides; a monogenic fact that declares another
/// mode (a dominant form of the gene) stays out.
fn inheritance_of(category: &str, gene: &str, declared: &str) -> Option<String> {
    if !matches!(category, "carrier" | "monogenic_pathogenic") {
        return None;
    }
    let inheritance = match declared {
        "AR" | "XL" => declared.to_string(),
        _ if category == "monogenic_pathogenic" && !declared.is_empty() => return None,
        _ => PANEL_INHERITANCE.get(gene)?.clone(),
    };
    matches!(inheritance.as_str(), "AR" | "XL").then_some(inheritance)
}

fn is_carrier_row(r: &FindingRow) -> Option<String> {
    if !is_present(r) {
        return None;
    }
    let gene = r.gene.as_deref()?.trim().to_uppercase();
    let declared = r.fact.0["condition"]["inheritance"].as_str().unwrap_or_default();
    inheritance_of(&r.category, &gene, declared)
}

/// The structural findings each of `datasets` holds in its stored file but has no finding row for:
/// gene (upper case) -> whether the importer would count any as sensitive. A reader that predates
/// `structural_facts` skipped them and still stored the whole file, so the file says what was left unread.
/// The flag is true when a file is lost or no longer parses: what that file left unread is then not known.
async fn unread_structural(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile_id: Uuid,
    datasets: &[Uuid],
) -> Result<(BTreeMap<String, bool>, bool)> {
    let files: Vec<(Uuid, String)> =
        sqlx::query_as("select id, encode(facts_blob, 'hex') from genome_dataset where id = any($1)")
            .bind(datasets)
            .fetch_all(&mut *conn)
            .await?;
    let mut out: BTreeMap<String, bool> = BTreeMap::new();
    let mut unreadable = false;
    for (dataset_id, sha) in files {
        let bytes = match blobs.get_bytes(BlobOwner::Profile(profile_id), &sha) {
            Ok(b) => b,
            Err(BlobError::NotFound) => {
                unreadable = true;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
            unreadable = true;
            continue;
        };
        if doc.get("structural_facts").is_none() {
            continue;
        }
        let read: BTreeSet<String> = sqlx::query_scalar("select fact_id from genome_finding where dataset_id = $1")
            .bind(dataset_id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
        for f in doc["structural_facts"].as_array().into_iter().flatten() {
            let Some(gene) = f["gene"]
                .as_str()
                .map(|g| g.trim().to_uppercase())
                .filter(|g| !g.is_empty())
            else {
                continue;
            };
            if read.contains(&stored_id(f)) {
                continue;
            }
            let sensitive = crate::ingest::sensitive_fact(f);
            *out.entry(gene).or_default() |= sensitive;
        }
    }
    Ok((out, unreadable))
}

/// A read-only transaction that reads one couple answer, both people, from one snapshot: REPEATABLE
/// READ, so a re-import, withdrawal or supersede that commits meanwhile shows on all of the answer or
/// none of it. The audit chain links rows only in READ COMMITTED, so the audit rows go in a transaction
/// of their own.
pub async fn begin_read(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    pool.begin_with("begin isolation level repeatable read read only").await
}

/// Read one profile's carrier facts and gene coverage. `name` is how the texts call this person.
pub async fn load_person(conn: &mut PgConnection, blobs: &BlobStore, profile_id: Uuid, name: &str) -> Result<Person> {
    let mut carried: BTreeMap<String, Carried> = BTreeMap::new();
    let mut other: BTreeMap<String, Other> = BTreeMap::new();
    let found = visible_rows(&mut *conn, profile_id, None).await?;
    let read: BTreeSet<String> = found
        .iter()
        .filter(|r| r.status == "current" && !is_unread(r.call_state.as_deref()))
        .map(|r| r.fact_id.clone())
        .collect();
    let mut not_called: BTreeMap<String, bool> = BTreeMap::new();
    // the genes each dataset names a variant finding in that it did not read
    let mut missed: HashMap<Uuid, Vec<String>> = HashMap::new();
    for r in found {
        let Some(gene) = r
            .gene
            .as_deref()
            .map(|g| g.trim().to_uppercase())
            .filter(|g| !g.is_empty())
        else {
            continue;
        };
        if r.status == "current"
            && r.verification_status != "refuted"
            && crate::schema::VARIANT_CATEGORIES.contains(&r.category.as_str())
            && is_unread(r.call_state.as_deref())
        {
            if !read.contains(&r.fact_id) {
                *not_called.entry(gene.clone()).or_default() |= r.sensitive;
            }
            missed.entry(r.dataset_id).or_default().push(gene);
            continue;
        }
        let Some(inheritance) = is_carrier_row(&r) else {
            if is_present(&r) {
                let o = other.entry(gene.clone()).or_default();
                o.assays.insert(r.assay.clone());
                o.sensitive |= r.sensitive || is_sensitive_gene(Some(&gene));
                if !o.src.contains(&r.src_id) {
                    o.src.push(r.src_id.clone());
                }
                if !o.fact_ids.contains(&r.fact_id) {
                    o.fact_ids.push(r.fact_id.clone());
                }
            }
            continue;
        };
        let c = carried.entry(gene.clone()).or_default();
        c.inheritance = inheritance;
        if c.condition.is_none() {
            c.condition = r.fact.0["condition"]["name"].as_str().map(str::to_string);
        }
        c.confirmed |= r.verification_status == "confirmed"
            || (SEQUENCING.contains(&r.assay.as_str()) && r.confidence != "unconfirmed");
        c.assays.insert(r.assay.clone());
        c.merge_zygosity(r.zygosity.as_deref());
        for v in r.fact.0["variants"].as_array().into_iter().flatten() {
            let key = v["vrs_id"]
                .as_str()
                .map_or_else(|| format!("{}:{}", v["chrom"], v["pos"]), str::to_string);
            c.variants.insert(key);
        }
        c.sensitive |= r.sensitive || is_sensitive_gene(Some(&gene));
        if !c.src.contains(&r.src_id) {
            c.src.push(r.src_id.clone());
        }
        if !c.fact_ids.contains(&r.fact_id) {
            c.fact_ids.push(r.fact_id.clone());
        }
    }
    let datasets = current_datasets(&mut *conn, profile_id, None).await?;
    let ids: Vec<Uuid> = datasets.iter().map(|d| d.id).collect();
    let rows = coverage_rows(&mut *conn, &ids).await?;
    let coverage = datasets
        .iter()
        .map(|d| {
            let mut genes: HashMap<String, String> = rows
                .iter()
                .filter(|c| c.dataset_id == d.id && c.scope == "gene" && coverage_counts(&d.assay, c.panel.as_deref()))
                .map(|c| (c.target.to_uppercase(), c.state.clone()))
                .collect();
            // the coverage may call the gene assessed, but this source left a site of it unread: it cannot
            // say that the gene holds no variant
            for gene in missed.get(&d.id).into_iter().flatten() {
                genes.insert(gene.clone(), "not_assessed".into());
            }
            (d.assay.clone(), genes)
        })
        .collect();
    other.retain(|g, _| !carried.contains_key(g));
    let (unread, unreadable) = unread_structural(&mut *conn, blobs, profile_id, &ids).await?;
    Ok(Person {
        name: name.to_string(),
        carried,
        other,
        coverage,
        unread,
        not_called,
        unreadable,
    })
}

fn side_out(side: &Side<'_>, lang: &str) -> Value {
    let plain = |state: &str, assay: Option<&String>, coverage: Value| {
        json!({
            "state": state,
            "label": text(&format!("side.{state}"), lang, &[]),
            "confirmed": Value::Null,
            "assays": assay.into_iter().collect::<Vec<_>>(),
            "zygosity": Value::Null,
            "coverage": coverage,
            "src": [],
        })
    };
    match side {
        Side::Carrier(c) => json!({
            "state": "carrier",
            "label": text(if c.confirmed { "side.carrier" } else { "side.carrier_unconfirmed" }, lang, &[]),
            "confirmed": c.confirmed,
            "assays": c.assays,
            "zygosity": c.zygosity,
            "coverage": Value::Null,
            "src": c.src,
        }),
        Side::Absent(Absent::NotDetected { partial, assay }) => json!({
            "state": "not_detected",
            "label": text(if *partial { "side.not_detected_partial" } else { "side.not_detected" }, lang, &[]),
            "confirmed": Value::Null,
            "assays": [assay],
            "zygosity": Value::Null,
            "coverage": if *partial { "partial" } else { "assessed" },
            "src": [],
        }),
        Side::Other(o) => json!({
            "state": "other_finding",
            "label": text("side.other_finding", lang, &[]),
            "confirmed": Value::Null,
            "assays": o.assays,
            "zygosity": Value::Null,
            "coverage": Value::Null,
            "src": o.src,
        }),
        Side::Absent(Absent::NotStated { assay }) => plain("not_stated", Some(assay), json!("not_stated")),
        Side::Absent(Absent::ProbedOnly { assay }) => plain("probed_only", Some(assay), json!("partial")),
        Side::Absent(Absent::NotAssessed) => plain("not_assessed", None, json!("not_assessed")),
        Side::Absent(absent @ (Absent::NotRead | Absent::Unreadable)) => {
            let label = if *absent == Absent::NotRead {
                "side.not_read"
            } else {
                "side.unreadable"
            };
            let mut out = plain("not_assessed", None, json!("not_assessed"));
            out["label"] = json!(text(label, lang, &[]));
            out["hint"] = json!("import_again");
            out
        }
        Side::Absent(Absent::NoGenome) => plain("no_genome", None, Value::Null),
    }
}

/// The kind of row, its wording key and its citation id, for two sides of one gene.
fn kind(inheritance: &str, a: &Side<'_>, b: &Side<'_>) -> (&'static str, &'static str) {
    let carrier = |s: &Side<'_>| matches!(s, Side::Carrier(_));
    let confirmed = |s: &Side<'_>| matches!(s, Side::Carrier(c) if c.confirmed);
    if inheritance == "XL" {
        return (if carrier(a) && carrier(b) { "xl_both" } else { "xl_one" }, "couple.xl");
    }
    // The 1 in 4 figure assumes one altered copy in each partner: one heterozygous variant per side.
    let single_het =
        |s: &Side<'_>| matches!(s, Side::Carrier(c) if c.zygosity.as_deref() == Some("het") && c.variants.len() <= 1);
    if carrier(a) && carrier(b) {
        let k = if !(confirmed(a) && confirmed(b)) {
            "ar_both_unconfirmed"
        } else if single_het(a) && single_het(b) {
            "ar_both"
        } else {
            "ar_both_no_figure"
        };
        return (k, "couple.ar");
    }
    let other = if carrier(a) { b } else { a };
    let k = match other {
        Side::Other(_) => "ar_one_other_finding",
        Side::Absent(Absent::NotDetected { .. }) => "ar_one_not_detected",
        Side::Absent(Absent::NotStated { .. }) => "ar_one_not_stated",
        Side::Absent(Absent::ProbedOnly { .. }) => "ar_one_probed",
        Side::Absent(Absent::NoGenome) => "ar_one_no_genome",
        _ => "ar_one_not_assessed",
    };
    (k, "couple.residual")
}

/// Order of rows: shared genes first, then X-linked, then one-side genes, withheld last.
fn rank(kind: &str) -> u8 {
    match kind {
        "ar_both" => 0,
        "ar_both_unconfirmed" | "ar_both_no_figure" => 1,
        "xl_both" | "xl_one" => 2,
        "withheld" => 9,
        _ => 3,
    }
}

/// The join's answer and what each side gave to it (for the audit).
#[derive(Debug, Clone, Default)]
pub struct Couple {
    pub rows: Vec<Value>,
    pub withheld: usize,
    /// Fact ids and src ids shown, per side.
    pub a_used: (Vec<String>, Vec<String>),
    pub b_used: (Vec<String>, Vec<String>),
    /// One text per person whose stored file holds structural findings never read (none in a gene
    /// withheld from this view): importing the file again reads them.
    pub import_again: Vec<String>,
}

/// Join two people gene by gene. `gate_a` and `gate_b` are each side's gate for the caller.
pub fn join(a: &Person, b: &Person, gate_a: &Gate, gate_b: &Gate, lang: &str) -> Result<Couple> {
    if gate_a.minor || gate_b.minor {
        return Err(Error::Invalid("the couple view never includes a minor".into()));
    }
    let open = gate_a.sensitive && gate_b.sensitive;
    let genes: BTreeSet<&String> = a.carried.keys().chain(b.carried.keys()).collect();
    let mut out = Couple::default();
    let mut rows: Vec<(u8, String, Value)> = Vec::new();
    for gene in genes {
        let (sa, sb) = (a.side(gene), b.side(gene));
        let carried: Vec<&Carried> = [&sa, &sb]
            .into_iter()
            .filter_map(|s| match s {
                Side::Carrier(c) => Some(*c),
                Side::Other(_) | Side::Absent(_) => None,
            })
            .collect();
        let others: Vec<&Other> = [&sa, &sb]
            .into_iter()
            .filter_map(|s| match s {
                Side::Other(o) => Some(*o),
                Side::Carrier(_) | Side::Absent(_) => None,
            })
            .collect();
        let inheritance = carried.first().map(|c| c.inheritance.clone()).unwrap_or_default();
        // An unread finding counts as a read one would: a sensitive one withholds the row.
        let unread_sensitive = [a, b]
            .iter()
            .any(|p| p.unread.get(gene.as_str()) == Some(&true) || p.not_called.get(gene.as_str()) == Some(&true));
        let sensitive = carried.iter().any(|c| c.sensitive)
            || others.iter().any(|o| o.sensitive)
            || unread_sensitive
            || is_sensitive_gene(Some(gene));
        if sensitive && !open {
            out.withheld += 1;
            rows.push((
                rank("withheld"),
                String::new(),
                json!({
                    "kind": "withheld", "gene": null, "inheritance": null, "condition": null,
                    "a": null, "b": null, "risk": null,
                    "text": text("row.withheld", lang, &[]), "counsel": text("counsel", lang, &[]), "cite": null,
                }),
            ));
            continue;
        }
        for (side, used) in [(&sa, &mut out.a_used), (&sb, &mut out.b_used)] {
            match side {
                Side::Carrier(c) => {
                    used.0.extend(c.fact_ids.iter().cloned());
                    used.1.extend(c.src.iter().cloned());
                }
                Side::Other(o) => {
                    used.0.extend(o.fact_ids.iter().cloned());
                    used.1.extend(o.src.iter().cloned());
                }
                Side::Absent(_) => {}
            }
        }
        let (mut k, cite_id) = kind(&inheritance, &sa, &sb);
        // A site not read, what a file left unread, or a file that cannot be read, may hold a second altered copy of the
        // gene: the figure assumes one copy per partner, so it is not given.
        let uncertain = k == "ar_both"
            && [a, b].iter().any(|p| {
                p.unreadable || p.unread.contains_key(gene.as_str()) || p.not_called.contains_key(gene.as_str())
            });
        if uncertain {
            k = "ar_both_no_figure";
        }
        let text_key = if uncertain {
            "row.ar_both_uncertain".to_string()
        } else {
            format!("row.{k}")
        };
        let (carrier, other) = if matches!(sa, Side::Carrier(_)) {
            (&a.name, &b.name)
        } else {
            (&b.name, &a.name)
        };
        let symbol = hgnc_case(gene);
        let vars = [
            ("gene", symbol.as_str()),
            ("carrier", carrier.as_str()),
            ("other", other.as_str()),
        ];
        rows.push((
            rank(k),
            gene.clone(),
            json!({
                "kind": k,
                "gene": symbol,
                "inheritance": inheritance,
                "condition": carried.iter().find_map(|c| c.condition.clone()),
                "a": side_out(&sa, lang),
                "b": side_out(&sb, lang),
                "risk": if k == "ar_both" { json!("1/4") } else { Value::Null },
                "text": text(&text_key, lang, &vars),
                "counsel": text("counsel", lang, &[]),
                "cite": cite(cite_id),
            }),
        ));
    }
    rows.sort_by(|x, y| (x.0, &x.1).cmp(&(y.0, &y.1)));
    out.rows = rows.into_iter().map(|(_, _, v)| v).collect();
    // Said for any unread gene the view may name, whether or not a row shows it: a person may carry
    // only what was not read, and then no row names the gene at all.
    for p in [a, b] {
        if p.unreadable {
            out.import_again
                .push(text("import_again_unreadable", lang, &[("name", p.name.as_str())]));
        } else if p.unread.values().any(|sensitive| !sensitive || open) {
            out.import_again
                .push(text("import_again", lang, &[("name", p.name.as_str())]));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carried(inheritance: &str, assay: &str, confirmed: bool) -> Carried {
        Carried {
            inheritance: inheritance.into(),
            confirmed,
            zygosity: Some("het".into()),
            assays: [assay.to_string()].into(),
            src: vec![format!("src_{assay}")],
            fact_ids: vec!["f_0000000000000001".into()],
            ..Carried::default()
        }
    }

    fn person(name: &str, genes: &[(&str, Carried)], coverage: &[(&str, &[(&str, &str)])]) -> Person {
        Person {
            name: name.into(),
            carried: genes.iter().map(|(g, c)| ((*g).to_string(), c.clone())).collect(),
            other: BTreeMap::new(),
            unread: BTreeMap::new(),
            not_called: BTreeMap::new(),
            unreadable: false,
            coverage: coverage
                .iter()
                .map(|(assay, genes)| {
                    (
                        (*assay).to_string(),
                        genes
                            .iter()
                            .map(|(g, s)| ((*g).to_string(), (*s).to_string()))
                            .collect(),
                    )
                })
                .collect(),
        }
    }

    fn adult(sensitive: bool) -> Gate {
        Gate::new(sensitive, false)
    }

    #[test]
    fn two_confirmed_carriers_of_one_recessive_gene_give_the_one_in_four_row() -> Result<()> {
        let alex = person("Alex", &[("GJB2", carried("AR", "wgs", true))], &[]);
        let sam = person("Sam", &[("GJB2", carried("AR", "wes", true))], &[]);
        let c = join(&alex, &sam, &adult(false), &adult(false), "en")?;
        assert_eq!(c.rows[0]["kind"], "ar_both");
        assert_eq!(c.rows[0]["risk"], "1/4");
        assert!(c.rows[0]["text"].as_str().unwrap_or_default().contains("1 in 4"));
        assert!(c.rows[0]["cite"].as_str().unwrap_or_default().starts_with("https://"));
        Ok(())
    }

    #[test]
    fn a_homozygous_or_two_variant_side_gives_no_figure() -> Result<()> {
        let alex = person("Alex", &[("GJB2", carried("AR", "wgs", true))], &[]);
        let mut hom = carried("AR", "wes", true);
        hom.zygosity = Some("hom".into());
        let mut two = carried("AR", "wes", true);
        two.variants = ["ga4gh:VA.one".to_string(), "ga4gh:VA.two".to_string()].into();
        for side in [hom, two] {
            let sam = person("Sam", &[("GJB2", side)], &[]);
            let c = join(&alex, &sam, &adult(false), &adult(false), "en")?;
            assert_eq!(c.rows[0]["kind"], "ar_both_no_figure");
            assert_eq!(c.rows[0]["risk"], Value::Null);
            assert!(!c.rows[0]["text"].as_str().unwrap_or_default().contains("chance"));
        }
        Ok(())
    }

    #[test]
    fn facts_that_disagree_on_zygosity_give_no_figure() -> Result<()> {
        let mut c = carried("AR", "wes", true);
        c.zygosity = None;
        for z in [Some("het"), None, Some("hom"), Some("het")] {
            c.merge_zygosity(z);
        }
        assert_eq!(c.zygosity, None);
        let mut same = carried("AR", "wes", true);
        same.merge_zygosity(Some("het"));
        assert_eq!(same.zygosity.as_deref(), Some("het"));
        let alex = person("Alex", &[("GJB2", carried("AR", "wgs", true))], &[]);
        let sam = person("Sam", &[("GJB2", c)], &[]);
        let j = join(&alex, &sam, &adult(false), &adult(false), "en")?;
        assert_eq!(j.rows[0]["kind"], "ar_both_no_figure");
        assert_eq!(j.rows[0]["risk"], Value::Null);
        Ok(())
    }

    #[test]
    fn inheritance_comes_from_the_fact_else_the_panel() {
        assert_eq!(inheritance_of("monogenic_pathogenic", "CFTR", ""), Some("AR".into()));
        assert_eq!(inheritance_of("monogenic_pathogenic", "CFTR", "AR"), Some("AR".into()));
        assert_eq!(inheritance_of("monogenic_pathogenic", "GJB2", "AD"), None);
        assert_eq!(inheritance_of("carrier", "DMD", ""), Some("XL".into()));
        assert_eq!(inheritance_of("monogenic_pathogenic", "LPA", ""), None);
        assert_eq!(inheritance_of("pgx", "CFTR", "AR"), None);
    }

    #[test]
    fn one_unconfirmed_side_gives_no_figure() -> Result<()> {
        let alex = person("Alex", &[("GJB2", carried("AR", "wgs", true))], &[]);
        let sam = person("Sam", &[("GJB2", carried("AR", "chip", false))], &[]);
        let c = join(&alex, &sam, &adult(false), &adult(false), "es")?;
        assert_eq!(c.rows[0]["kind"], "ar_both_unconfirmed");
        assert_eq!(c.rows[0]["risk"], Value::Null);
        assert_eq!(c.rows[0]["b"]["label"], text("side.carrier_unconfirmed", "es", &[]));
        assert!(!c.rows[0]["text"].as_str().unwrap_or_default().contains("1 entre 4"));
        // the way to a figure that exists: nothing records a clinical test as the confirmation
        for (lang, end) in [
            ("en", "until both results are confirmed by sequencing."),
            (
                "es",
                "hasta que los dos resultados estén confirmados por secuenciación.",
            ),
            ("de", "wenn beide Ergebnisse durch Sequenzierung bestätigt sind."),
            (
                "fr",
                "tant que les deux résultats ne sont pas confirmés par séquençage.",
            ),
            ("ca", "fins que els dos resultats estiguin confirmats per seqüenciació."),
            (
                "it",
                "finché entrambi i risultati non sono confermati con il sequenziamento.",
            ),
            ("pt", "até os dois resultados estarem confirmados por sequenciação."),
        ] {
            let said = text("row.ar_both_unconfirmed", lang, &[]);
            assert!(said.ends_with(end), "{lang}: {said}");
        }
        Ok(())
    }

    #[test]
    fn the_partner_side_reads_its_coverage() {
        let sam = person(
            "Sam",
            &[],
            &[
                ("chip", &[("GJB2", "partial")]),
                (
                    "wgs",
                    &[("CFTR", "assessed"), ("HBB", "partial"), ("SMN1", "not_assessed")],
                ),
            ],
        );
        assert_eq!(
            sam.absent("CFTR"),
            Absent::NotDetected {
                partial: false,
                assay: "wgs".into()
            }
        );
        assert_eq!(
            sam.absent("HBB"),
            Absent::NotDetected {
                partial: true,
                assay: "wgs".into()
            }
        );
        // The chip probed GJB2, but the whole genome read it: the genome's statement is the stronger one.
        assert_eq!(sam.absent("GJB2"), Absent::NotStated { assay: "wgs".into() });
        let chip_only = person("Sam", &[], &[("chip", &[("GJB2", "partial")])]);
        // A variant-only VCF lists what it found, so its "assessed" row is no negative result.
        let vcf = person("Sam", &[], &[("vcf_only", &[("PAH", "assessed"), ("HBB", "partial")])]);
        assert_eq!(vcf.absent("PAH"), Absent::NotAssessed);
        assert_eq!(vcf.absent("HBB"), Absent::NotAssessed);
        assert_eq!(chip_only.absent("GJB2"), Absent::ProbedOnly { assay: "chip".into() });
        assert_eq!(sam.absent("SMN1"), Absent::NotAssessed);
        // A whole genome with no row for the gene found nothing there, but says nothing of its coverage.
        assert_eq!(sam.absent("PAH"), Absent::NotStated { assay: "wgs".into() });
        // A chip with no row for the gene did not read it.
        let chip = person("Sam", &[], &[("chip", &[])]);
        assert_eq!(chip.absent("PAH"), Absent::NotAssessed);
        // No current dataset at all.
        assert_eq!(person("Carmen", &[], &[]).absent("CFTR"), Absent::NoGenome);
    }

    #[test]
    fn only_carrier_and_acmg_rows_of_a_sequencing_source_count() {
        assert!(coverage_counts("wgs", Some("carrier")));
        assert!(coverage_counts("wgs", Some("acmg_sf_v3.3")));
        assert!(!coverage_counts("wgs", Some("cpic")));
        assert!(!coverage_counts("wgs", None));
        assert!(coverage_counts("chip", Some("cpic")));
    }

    #[test]
    fn another_finding_in_the_gene_is_never_read_as_not_detected() -> Result<()> {
        let sam = person("Sam", &[("BRCA2", carried("AR", "chip", false))], &[]);
        let mut alex = person("Alex", &[], &[("wgs", &[("BRCA2", "assessed")])]);
        alex.other.insert(
            "BRCA2".into(),
            Other {
                assays: ["wgs".to_string()].into(),
                src: vec!["src_wgs".into()],
                fact_ids: vec!["f_0000000000000002".into()],
                sensitive: true,
            },
        );
        let c = join(&alex, &sam, &adult(true), &adult(true), "en")?;
        assert_eq!(c.rows[0]["kind"], "ar_one_other_finding");
        assert_eq!(c.rows[0]["a"]["state"], "other_finding");
        assert_eq!(c.rows[0]["a"]["src"], json!(["src_wgs"]));
        assert_eq!(c.rows[0]["risk"], Value::Null);
        assert!(!c.rows[0].to_string().contains("not_detected"));
        assert_eq!(c.a_used.0, vec!["f_0000000000000002".to_string()]);
        // Its sensitive flag closes the row like a carrier fact's would.
        let c = join(&alex, &sam, &adult(false), &adult(true), "en")?;
        assert_eq!(c.rows[0]["kind"], "withheld");
        assert!(c.a_used.0.is_empty());
        Ok(())
    }

    #[test]
    fn one_side_kinds_and_x_linked_rows() -> Result<()> {
        let alex = person(
            "Alex",
            &[
                ("CFTR", carried("AR", "wgs", true)),
                ("GALT", carried("AR", "wgs", true)),
                ("HBB", carried("AR", "wgs", true)),
                ("PAH", carried("AR", "wgs", true)),
                ("DMD", carried("XL", "wgs", true)),
            ],
            &[],
        );
        let sam = person(
            "Sam",
            &[],
            &[
                ("chip", &[("HBB", "partial")]),
                ("vcf_only", &[("PAH", "assessed"), ("CFTR", "not_assessed")]),
            ],
        );
        let c = join(&alex, &sam, &adult(false), &adult(false), "en")?;
        let kinds: Vec<(&str, &str)> = c
            .rows
            .iter()
            .map(|r| {
                (
                    r["gene"].as_str().unwrap_or_default(),
                    r["kind"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("DMD", "xl_one"),
                ("CFTR", "ar_one_not_assessed"),
                ("GALT", "ar_one_not_assessed"),
                ("HBB", "ar_one_probed"),
                // A variant-only VCF that lists PAH as assessed still cannot say PAH holds no variant.
                ("PAH", "ar_one_not_assessed"),
            ]
        );
        let cftr = c.rows[1]["text"].as_str().unwrap_or_default();
        assert!(cftr.contains("not assessed is not the same as not a carrier"), "{cftr}");
        assert!(!cftr.contains("not detected"), "{cftr}");
        let rosa = person("Rosa", &[], &[("wgs", &[])]);
        let c = join(&alex, &rosa, &adult(false), &adult(false), "en")?;
        assert_eq!(c.rows[2]["kind"], "ar_one_not_stated");
        assert_eq!(
            c.rows[2]["b"]["label"],
            "Not detected; coverage of this gene not stated"
        );
        let carmen = person("Carmen", &[], &[]);
        let c = join(&alex, &carmen, &adult(false), &adult(false), "en")?;
        assert_eq!(c.rows[1]["kind"], "ar_one_no_genome");
        assert_eq!(c.rows[1]["b"]["label"], "No genome data");
        assert!(c.rows.iter().all(|r| r["risk"].is_null()));
        Ok(())
    }

    #[test]
    fn a_sensitive_gene_is_named_only_when_both_gates_open() -> Result<()> {
        let mut brca2 = carried("AR", "wgs", true);
        brca2.sensitive = true;
        let alex = person("Alex", &[("BRCA2", brca2)], &[]);
        let sam = person("Sam", &[], &[]);
        for (ga, gb) in [(true, false), (false, true), (false, false)] {
            let c = join(&alex, &sam, &adult(ga), &adult(gb), "en")?;
            assert_eq!(c.withheld, 1);
            assert_eq!(c.rows[0]["kind"], "withheld");
            assert!(!c.rows[0].to_string().contains("BRCA2"), "{}", c.rows[0]);
            assert!(c.a_used.0.is_empty());
        }
        let c = join(&alex, &sam, &adult(true), &adult(true), "en")?;
        assert_eq!(c.rows[0]["gene"], "BRCA2");
        Ok(())
    }

    #[test]
    fn a_side_whose_stored_file_is_lost_is_not_checked_and_gives_no_figure() -> Result<()> {
        let alex = person(
            "Alex",
            &[
                ("GJB2", carried("AR", "wgs", true)),
                ("CFTR", carried("AR", "wgs", true)),
            ],
            &[],
        );
        // Sam's whole genome says CFTR was assessed, but its stored file is lost: what it left unread,
        // in any gene, is not known.
        let mut sam = person(
            "Sam",
            &[("GJB2", carried("AR", "wes", true))],
            &[("wgs", &[("CFTR", "assessed")])],
        );
        sam.unreadable = true;
        let c = join(&alex, &sam, &adult(false), &adult(false), "en")?;
        let row = |gene: &str| c.rows.iter().find(|r| r["gene"] == gene).cloned().unwrap_or_default();
        let gjb2 = row("GJB2");
        assert_eq!(gjb2["kind"], "ar_both_no_figure", "{gjb2}");
        assert_eq!(gjb2["risk"], Value::Null, "{gjb2}");
        let cftr = row("CFTR");
        assert_eq!(cftr["kind"], "ar_one_not_assessed", "{cftr}");
        assert_eq!(cftr["b"]["state"], "not_assessed", "{cftr}");
        assert_eq!(cftr["b"]["label"], text("side.unreadable", "en", &[]), "{cftr}");
        assert_eq!(cftr["b"]["hint"], "import_again", "{cftr}");
        assert!(
            !c.rows.iter().any(|r| r.to_string().contains("not_detected")),
            "{:?}",
            c.rows
        );
        assert_eq!(c.import_again.len(), 1, "{:?}", c.import_again);
        assert!(c.import_again[0].contains("Sam") && c.import_again[0].contains("not checked"));
        Ok(())
    }

    #[test]
    fn missing_facts_file_uses_uncertainty_text_not_different_genotype() -> Result<()> {
        let alex = person("Alex", &[("GJB2", carried("AR", "wgs", true))], &[]);
        let mut sam = person("Sam", &[("GJB2", carried("AR", "wes", true))], &[]);
        sam.unreadable = true;
        let c = join(&alex, &sam, &adult(false), &adult(false), "en")?;
        let gjb2 = c.rows.iter().find(|r| r["gene"] == "GJB2").cloned().unwrap_or_default();
        assert_eq!(gjb2["kind"], "ar_both_no_figure", "{gjb2}");
        assert_eq!(gjb2["risk"], Value::Null, "{gjb2}");
        let msg = gjb2["text"].as_str().unwrap_or_default();
        assert!(
            msg.contains("cannot be established"),
            "missing facts should report uncertainty, got: {msg}"
        );
        assert!(
            !msg.contains("is not a single heterozygous variant"),
            "missing facts must not claim a different genotype, got: {msg}"
        );
        Ok(())
    }

    #[test]
    fn a_minor_is_never_joined() {
        let p = Person::default();
        assert!(join(&p, &p, &Gate::new(true, true), &adult(true), "en").is_err());
    }

    #[test]
    fn every_template_has_both_languages() {
        for k in template_keys() {
            for lang in ["en", "es"] {
                assert!(
                    DATA.templates[&k][lang].as_str().is_some_and(|s| !s.is_empty()),
                    "{k} {lang}"
                );
            }
        }
        assert_eq!(DATA.cites.len(), 3);
    }
}
