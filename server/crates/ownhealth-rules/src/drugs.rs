//! check_drug (`state/drugs.py`): PGx facts + current medications + relevant labs + CYP2D6
//! phenoconversion (genomics.md 8).
//!
//! Guidance is quoted verbatim from the bundled CPIC snapshot (CC0, from CPIC's own API) with its
//! classification, the pair's CPIC level and the guideline URL. Nothing from ClinPGx or PharmGKB
//! (CC BY-SA 4.0) is bundled. DPWG text is quoted from the person's own genome file, as received and
//! for the genotype phenotype only. Our own words never advise: they say what the record holds and
//! what is not assessed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, OnceLock};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::Scopes;
use ownhealth_core::records::active_medications;
use ownhealth_core::{Error, Result};
use ownhealth_genome::forms::{is_guidance_level, is_guideline_url};
use ownhealth_genome::pgx_result::{PgxResult, any_differ, scored_as};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::engine::{Finding, casefold, drug_key, evaluate_lab, iso, lab_sources, med_drug, phen, str_of};
use crate::genome;
use crate::num::{self, dec, num};
use crate::pack::{P, Pack, cpic_snapshot, load_pack, shipped_files, text};
use crate::phenotype::words;
use crate::rendering::capitalize;

/// CPIC looks these genes up by activity score.
const AS_GENES: [&str; 3] = ["CYP2D6", "CYP2C9", "DPYD"];
const NO_RESULT: &str = "No Result";
/// The drug check's texts outside the rule pack (DPWG), so the pack and its hash stay as shipped.
const OWN_TEXTS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../data/rules/check_drug.yaml"
));

/// One `check_drug.yaml` template in `lang` (en or es).
fn own_text(key: &str, lang: &str) -> Result<String> {
    static DOC: OnceLock<std::result::Result<Value, String>> = OnceLock::new();
    let doc = DOC
        .get_or_init(|| serde_yaml::from_str(OWN_TEXTS).map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| Error::Invalid(format!("check_drug.yaml: {e}")))?;
    doc.get("templates")
        .and_then(|t| t.get(key))
        .and_then(|t| t.get(lang))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid(format!("check_drug.yaml: no {lang} text for {key}")))
}

/// A DPWG entry of a fact's drug_guidance, kept only when it quotes text for the finding's own
/// (genotype) phenotype. The file is untrusted: its url is kept only as an https URL and its level
/// only as a short code or a listed word, so neither carries free text past the quote's untrusted wrapper.
fn dpwg_row(gene: &str, phenotype: Option<&str>, d: &Value) -> Option<Value> {
    let text = d["recommendation"]["text"]
        .as_str()
        .or_else(|| d["recommendation"].as_str())?;
    if text.trim().is_empty() {
        return None;
    }
    if let Some(p) = d["phenotype"].as_str() {
        // an HLA finding reads "<marker> positive" or "<marker> negative" here
        let call = phenotype.filter(|_| gene.starts_with("HLA-")).and_then(|f| {
            f.strip_suffix(" positive")
                .map(|marker| (marker, true))
                .or_else(|| f.strip_suffix(" negative").map(|marker| (marker, false)))
        });
        let fits = match call {
            Some((marker, positive)) => ownhealth_genome::hla_label_fits(marker, positive, Some(p)),
            None => ownhealth_genome::pgx_result::label_fits(gene, phenotype, p),
        };
        if !fits {
            return None;
        }
    }
    let url = d["url"].as_str().filter(|u| is_guideline_url(u));
    let level = d["level"].as_str().filter(|l| is_guidance_level(l));
    Some(json!({
        "level": level,
        "url": url,
        "quote": {"trust": "untrusted_text", "origin": "genome_facts", "text": text},
    }))
}

/// Every generic and brand name of the shipped `drugs.yaml`, as written there. It holds each name of the CPIC snapshot.
static SHIPPED_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let files = shipped_files().unwrap_or_default();
    let drugs = files.get("drugs.yaml").and_then(|f| f["drugs"].as_object());
    drugs
        .into_iter()
        .flatten()
        .flat_map(|(key, aliases)| {
            std::iter::once(key.clone()).chain(aliases.as_array().into_iter().flatten().map(text))
        })
        .collect()
});

/// Whether OwnHealth ships this drug name, letter for letter.
pub fn is_shipped_name(name: &str) -> bool {
    SHIPPED_NAMES.contains(name)
}

fn arr<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Map<String, Value>> + 'a {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

/// `{name: drugid}` of the snapshot's drugs and drugs_ids_only (later entries win).
fn drug_ids(snap: &Value) -> HashMap<String, Value> {
    arr(snap, "drugs")
        .chain(arr(snap, "drugs_ids_only"))
        .map(|d| {
            (
                d.get("name").map(text).unwrap_or_default(),
                d.get("drugid").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

/// Edit distance between two names, counted in characters (insert, delete, change, or swap two
/// neighbours), so "omeprasol" is 1 from "omeprazol" and "ibuprofeon" 1 from "ibuprofeno".
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = d;
        }
    }
    rows[a.len()][b.len()]
}

/// What the drug table covers and the names closest to one it does not know: how many drugs it
/// knows (those with CPIC gene-drug guidance and the ones without, such as the FDA's CYP inhibitors,
/// that a check still names), and up to three names, as written in the table (a
/// generic or brand name in English or Spanish), that are one or two letters away or start the
/// same way. One name per drug, nearest first.
pub fn unknown_drug_help(pack: &Pack, name: &str) -> (usize, Vec<String>) {
    let wanted = crate::engine::norm_drug(name);
    let wanted = wanted.split_whitespace().next().unwrap_or_default().to_string();
    // nothing typed: nothing is near it
    if wanted.is_empty() {
        return (pack.drugs.len(), Vec::new());
    }
    let n = wanted.chars().count();
    let near = n.div_ceil(4).clamp(1, 2);
    let mut best: Vec<(usize, String)> = Vec::new();
    for (key, aliases) in &pack.drugs {
        let names = std::iter::once(key.clone()).chain(aliases.as_array().into_iter().flatten().map(text));
        let hit = names
            .filter_map(|shown| {
                let norm = crate::engine::norm_drug(&shown);
                let d = distance(&wanted, &norm);
                let prefix = n >= 4 && norm.starts_with(&wanted);
                (d <= near || prefix).then_some((if prefix { 0 } else { d }, shown))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if let Some(hit) = hit {
            best.push(hit);
        }
    }
    best.sort();
    (pack.drugs.len(), best.into_iter().take(3).map(|(_, s)| s).collect())
}

/// es/en generic or brand name, or a CPIC drug id, to `{cpic_drug_id, name}`. None when unknown.
pub fn resolve(pack: &Pack, snap: &Value, name: &str) -> Option<Value> {
    let raw = name.trim();
    if raw.is_empty() {
        return None;
    }
    let ids = drug_ids(snap);
    let wanted = casefold(raw);
    let by_id = ids
        .iter()
        .find(|(_, v)| v.as_str().is_some_and(|id| casefold(id) == wanted))
        .map(|(k, _)| k.clone());
    let key = by_id.or_else(|| drug_key(pack, Some(raw)))?;
    Some(json!({"cpic_drug_id": ids.get(&key).cloned().unwrap_or(Value::Null), "name": key}))
}

/// `format(score.normalize(), "f")`, with `.0` when integral.
pub fn score_key(score: &Decimal) -> String {
    let s = num(&score.normalize());
    if s.contains('.') { s } else { format!("{s}.0") }
}

fn norm_value(gene: &str, v: Option<&str>) -> String {
    let mut v = v.unwrap_or_default().trim();
    if v.to_uppercase().starts_with(&gene.to_uppercase()) {
        v = v.get(gene.len()..).unwrap_or_default();
    }
    phen(Some(v))
}

#[derive(Debug, Clone)]
struct Person {
    phenotype: Option<String>,
    activity_score: Option<Decimal>,
}

impl Person {
    fn of(f: &Finding) -> Person {
        Person {
            phenotype: f.phenotype.clone(),
            activity_score: f.activity_score,
        }
    }
}

/// Does a CPIC recommendation's lookup key fit the person's per-gene values?
fn matches(rec: &Map<String, Value>, person: &HashMap<String, Person>) -> bool {
    let empty = Map::new();
    let lookup = rec.get("lookupkey").and_then(Value::as_object).unwrap_or(&empty);
    for (gene, key) in lookup {
        let key = text(key);
        let Some(p) = person.get(gene) else {
            if key != NO_RESULT {
                return false;
            }
            continue;
        };
        match p.activity_score {
            Some(score) if AS_GENES.contains(&gene.as_str()) => {
                if let Some(floor) = key.strip_prefix('≥') {
                    if num::parse(floor).is_none_or(|f| score < f) {
                        return false;
                    }
                } else if key == "n/a" || key == NO_RESULT || num::parse(&key) != Some(score) {
                    return false;
                }
            }
            _ => {
                let of = |k: &str| {
                    rec.get(k)
                        .and_then(|m| m.get(gene))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                };
                let phen = norm_value(gene, of("phenotypes").or_else(|| of("allelestatus")));
                let mine = norm_value(gene, p.phenotype.as_deref());
                if norm_value(gene, Some(&key)) != mine && phen != mine {
                    return false;
                }
            }
        }
    }
    true
}

/// Whether an HLA marker of the drug was found.
fn has_positive_marker(person: &HashMap<String, Person>) -> bool {
    person
        .iter()
        .any(|(g, p)| g.starts_with("HLA-") && p.phenotype.as_deref().is_some_and(|p| p.ends_with(" positive")))
}

fn lookup_values(r: &Map<String, Value>) -> Vec<String> {
    r.get("lookupkey")
        .and_then(Value::as_object)
        .map(|m| m.values().map(text).collect())
        .unwrap_or_default()
}

fn guidance_for<'a>(snap: &'a Value, drug_id: &str, person: &HashMap<String, Person>) -> Vec<&'a Map<String, Value>> {
    let recs: Vec<&Map<String, Value>> = arr(snap, "recommendations")
        .filter(|r| str_of(r, "drugid") == Some(drug_id) && matches(r, person))
        .collect();
    let mut exact: Vec<&Map<String, Value>> = recs
        .iter()
        .copied()
        .filter(|r| !lookup_values(r).iter().any(|v| v.starts_with('≥')))
        .collect();
    if exact.is_empty() && !recs.is_empty() {
        // only "≥" bands matched: the highest one stands in for the score
        let top = recs
            .iter()
            .flat_map(|r| lookup_values(r))
            .filter_map(|v| v.strip_prefix('≥').and_then(num::parse))
            .max();
        if let Some(top) = top {
            let want = format!("≥{}", score_key(&top));
            exact = recs.into_iter().filter(|r| lookup_values(r).contains(&want)).collect();
        }
    }
    let useful: Vec<_> = exact
        .iter()
        .copied()
        .filter(|r| str_of(r, "classification") != Some("No Recommendation"))
        .collect();
    if useful.is_empty() { exact } else { useful }
}

/// The CPIC activity-score band of a (converted) score; min/max inclusive, above/below exclusive.
pub fn band(pack: &Pack, score: Decimal) -> Option<String> {
    let bands = pack.phenoconversion.get("rule")?.get("bands")?.as_array()?;
    for b in bands.iter().filter_map(Value::as_object) {
        let lo_ok = match b.get("above") {
            Some(a) => dec(Some(a)).is_some_and(|a| score > a),
            None => dec(b.get("min")).is_some_and(|m| score >= m),
        };
        let below = b.contains_key("below");
        let hi = if below { dec(b.get("below")) } else { dec(b.get("max")) };
        let hi_ok = hi.is_none_or(|h| if below { score < h } else { score <= h });
        if lo_ok && hi_ok {
            return b.get("phenotype").map(text);
        }
    }
    None
}

fn inhibitors<'a>(
    pack: &Pack,
    gene: &str,
    meds: &[&'a Map<String, Value>],
) -> Vec<(&'static str, &'a Map<String, Value>)> {
    let table = pack
        .phenoconversion
        .get("inhibitors")
        .and_then(|t| t.get(gene))
        .cloned()
        .unwrap_or(Value::Null);
    let mut out = Vec::new();
    for &med in meds {
        let Some(k) = med_drug(pack, med) else { continue };
        for strength in ["strong", "moderate"] {
            let listed = table
                .get(strength)
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(k.as_str())));
            if listed {
                out.push((strength, med));
                break;
            }
        }
    }
    out.sort_by_key(|(s, m)| (*s != "strong", str_of(m, "name").unwrap_or_default().to_lowercase()));
    out
}

fn med_label(m: &Map<String, Value>) -> String {
    [str_of(m, "name"), str_of(m, "strength")]
        .into_iter()
        .flatten()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The HLA marker CPIC ties to this drug, per gene: the snapshot keys a recommendation by `*58:01 positive`.
fn hla_markers(snap: &Value, drug_id: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for r in arr(snap, "recommendations").filter(|r| str_of(r, "drugid") == Some(drug_id)) {
        for (gene, key) in r.get("lookupkey").and_then(Value::as_object).into_iter().flatten() {
            if let Some(allele) = key
                .as_str()
                .and_then(|k| k.strip_suffix(" positive").or_else(|| k.strip_suffix(" negative")))
                && gene.starts_with("HLA-")
            {
                out.entry(gene.clone()).or_default().insert(format!("{gene}{allele}"));
            }
        }
    }
    out
}

#[derive(Default)]
struct MarkerCall<'a> {
    row: Option<&'a Value>,
    positive: bool,
    negative: bool,
    ambiguous: bool,
    unknown: bool,
}

/// Decide the requested marker across all visible sources. Rank only within
/// a result, breaking equal-confidence ties by a stable source identifier.
fn marker_call<'a>(rows: &'a [Value], gene: &str, marker: &str) -> MarkerCall<'a> {
    let mut call = MarkerCall::default();
    let mut best = None;
    for row in rows
        .iter()
        .filter(|r| r["gene"] == gene && matches!(r["category"].as_str(), Some("hla" | "pgx")))
    {
        use ownhealth_genome::HlaEvidence;
        let positive = match ownhealth_genome::hla_evidence(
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
        let rank = ownhealth_genome::CONFIDENCE
            .iter()
            .position(|&c| c == confidence)
            .unwrap_or(usize::MAX);
        let key = (!positive, rank, row["src"].as_str(), row["fact_id"].as_str());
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

#[derive(serde::Deserialize)]
struct HlaRecommendations {
    standard: Vec<u64>,
    dose_change: Vec<u64>,
    positive: Vec<u64>,
    no_recommendation: Vec<u64>,
}

fn hla_recommendations() -> Result<&'static HlaRecommendations> {
    static IDS: OnceLock<std::result::Result<HlaRecommendations, String>> = OnceLock::new();
    IDS.get_or_init(|| {
        serde_json::from_str(include_str!("../../../../data/rules/cpic/hla.json")).map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| Error::Invalid(format!("CPIC HLA: {e}")))
}

fn cyp_phenotype(r: &Map<String, Value>) -> Option<&str> {
    r.get("phenotypes")?.get("CYP2C9")?.as_str()
}

fn confidence_rank(f: &Finding) -> usize {
    ownhealth_genome::CONFIDENCE
        .iter()
        .position(|&c| f.confidence == c)
        .unwrap_or(usize::MAX)
}

fn score_of(f: &Finding) -> Option<f64> {
    f.activity_score.and_then(|s| num(&s).parse().ok())
}

fn pgx_result(gene: &str, f: &Finding) -> PgxResult {
    PgxResult::new(gene, f.phenotype.as_deref(), score_of(f), f.diplotype.as_deref())
}

/// Whether the result is the one that CPIC's usual dose is written for. The score decides where CPIC looks the gene up by score.
fn is_standard_dosing(pack: &Pack, gene: &str, p: &Person) -> bool {
    let normal = |p: &str| p == "normal" || p == "typical" || p.starts_with("normal ") || p.starts_with("extensive");
    match p.activity_score {
        Some(score) if gene == "CYP2D6" => band(pack, score).is_some_and(|b| normal(&norm_value(gene, Some(&b)))),
        Some(score) if AS_GENES.contains(&gene) => score == Decimal::from(2),
        _ => {
            let phenotype = norm_value(gene, p.phenotype.as_deref());
            // CPIC's usual tacrolimus dose is the one for people who do not express CYP3A5.
            if gene == "CYP3A5" {
                phenotype == "poor metabolizer"
            } else {
                normal(&phenotype)
            }
        }
    }
}

/// CPIC's usual-dose texts for a drug, by population: the ones it gives when a gene is normal and every other gene
/// it reads is normal too or has no result. CPIC gives the same text for some other results (clopidogrel for a
/// rapid CYP2C19 metabolizer), so the text decides, not the result.
fn usual_texts(pack: &Pack, snap: &Value, drug_id: &str) -> BTreeSet<(String, String)> {
    arr(snap, "recommendations")
        .filter(|r| str_of(r, "drugid") == Some(drug_id) && str_of(r, "classification") != Some("No Recommendation"))
        .filter(|r| {
            let mut normal = false;
            r.get("lookupkey").and_then(Value::as_object).is_some_and(|lookup| {
                lookup.iter().all(|(gene, key)| {
                    let key = text(key);
                    let score = num::parse(&key).filter(|_| AS_GENES.contains(&gene.as_str()));
                    let unread = [NO_RESULT, "Indeterminate", "n/a"].contains(&key.as_str());
                    let person = Person {
                        phenotype: Some(key),
                        activity_score: score,
                    };
                    let usual = is_standard_dosing(pack, gene, &person);
                    normal |= usual;
                    usual || unread
                })
            }) && normal
        })
        .map(population_and_text)
        .collect()
}

/// What two CPIC rows are compared by. It is never quoted: two spellings of a phenotype are one text.
fn population_and_text(r: &Map<String, Value>) -> (String, String) {
    let of = |k: &str| r.get(k).map(text).unwrap_or_default().trim().to_string();
    let words = of("drugrecommendation").to_lowercase();
    (of("population"), ownhealth_genome::pgx_result::phenotype_word(&words))
}

/// What CPIC answers to one reading of the files.
struct Answer<'a> {
    kind: &'static str,
    /// The place of the reading in `readings`.
    reading: usize,
    /// The values the rows were looked up with.
    read: HashMap<String, Person>,
    /// The CYP2C9 score and phenotype of the reading do not fit together.
    odd: bool,
    rows: Vec<&'a Map<String, Value>>,
}

/// The day a drug check answers for, and the state of the record it reads.
#[derive(Debug, Clone, Copy)]
pub enum DrugDay<'a> {
    /// The record as it is.
    Now(NaiveDate),
    /// The record as it was at the end of a past day, read only from these sources: of those that [`past_sources`]
    /// names, the ones that the reader may see.
    Past(NaiveDate, &'a HashSet<String>),
}

impl DrugDay<'_> {
    pub fn day(self) -> NaiveDate {
        match self {
            Self::Now(day) | Self::Past(day, _) => day,
        }
    }

    fn known_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Now(_) => None,
            Self::Past(day, _) => ownhealth_genome::findings::as_of_bound(Some(day)),
        }
    }
}

/// The medicines and supplements taken on that day.
async fn medicines(
    conn: &mut PgConnection,
    profile_id: Uuid,
    scopes: &Scopes,
    on: DrugDay<'_>,
) -> Result<Vec<Map<String, Value>>> {
    if !scopes.contains("read:records") {
        return Ok(Vec::new());
    }
    let sensitive = scopes.contains("read:sensitive");
    active_medications(conn, profile_id, Some(on.day()), on.known_at(), None, sensitive).await
}

/// The labs that a prescriber of the drug looks at: the group of each, and its entry in the pack.
fn labs_of<'a>(pack: &'a Pack, key: &str) -> Vec<(String, &'a Value)> {
    let mut labs = Vec::new();
    for item in pack.drug_labs.get(key).and_then(Value::as_array).into_iter().flatten() {
        let group = item.get("lab").map(text).unwrap_or_default();
        labs.push((group, item));
    }
    labs
}

/// The sources of every medicine and lab result on file at the end of a past day. The caller asks which of them the
/// reader may see, before anything is calculated. An unknown drug has no labs; the check itself refuses it.
pub async fn past_sources(
    conn: &mut PgConnection,
    profile_id: Uuid,
    drug: &str,
    scopes: &Scopes,
    day: NaiveDate,
) -> Result<Vec<String>> {
    let pack = load_pack()?;
    let none = HashSet::new();
    let on = DrugDay::Past(day, &none);
    let mut sources: Vec<String> = medicines(&mut *conn, profile_id, scopes, on)
        .await?
        .iter()
        .filter_map(|m| str_of(m, "src_id").map(str::to_string))
        .collect();
    if scopes.contains("read:labs")
        && let Some(resolved) = resolve(&pack, cpic_snapshot()?, drug)
    {
        for (group, _) in labs_of(&pack, resolved["name"].as_str().unwrap_or_default()) {
            sources.extend(lab_sources(&mut *conn, profile_id, day, &pack, on.known_at(), &group).await?);
        }
    }
    Ok(sources)
}

/// mcp.md 5.6 `data`: drug, pgx[], phenoconversion[], current_medications_relevant[],
/// relevant_labs[], guidance[] (quoted, cited), not_assessed[], withheld.by_scope. An unknown drug is
/// `Error::NotFound` (never "no interaction").
pub async fn check_drug(
    conn: &mut PgConnection,
    profile_id: Uuid,
    drug: &str,
    scopes: &Scopes,
    lang: &str,
    on: DrugDay<'_>,
) -> Result<Value> {
    let pack = load_pack()?;
    let snap = cpic_snapshot()?;
    let lang = ownhealth_core::langs::lang_or_default(lang);
    let resolved = resolve(&pack, snap, drug).ok_or_else(|| Error::NotFound(format!("Unknown drug '{drug}'.")))?;
    let key = resolved["name"].as_str().unwrap_or_default().to_string();
    let drug_id = resolved["cpic_drug_id"].as_str().map(str::to_string);
    let as_of = on.day();
    let t = |k: &str, params: &[(&str, P)]| pack.text(k, lang, params);
    let has_genome = scopes.contains("read:genome");
    let has_records = scopes.contains("read:records");
    let has_labs = scopes.contains("read:labs");
    let by_scope: Vec<&str> = [("genome", has_genome), ("records", has_records), ("labs", has_labs)]
        .into_iter()
        .filter(|(_, ok)| !ok)
        .map(|(d, _)| d)
        .collect();

    let pairs: Vec<&Map<String, Value>> = arr(snap, "pairs")
        .filter(|p| str_of(p, "drugname") == Some(&key))
        .collect();
    let genes: Vec<String> = pairs
        .iter()
        .filter_map(|p| str_of(p, "genesymbol").map(str::to_string))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let level: HashMap<String, String> = pairs
        .iter()
        .map(|p| {
            (
                p.get("genesymbol").map(text).unwrap_or_default(),
                p.get("cpiclevel").map(text).unwrap_or_default(),
            )
        })
        .collect();
    let gid = arr(snap, "drugs")
        .find(|d| str_of(d, "name") == Some(&key))
        .and_then(|d| d.get("guidelineid").cloned())
        .filter(|g| !g.is_null());
    let guideline = gid.and_then(|gid| arr(snap, "guidelines").find(|g| g.get("id") == Some(&gid)));
    let url = match guideline {
        Some(g) => g.get("url").cloned().unwrap_or(Value::Null),
        None => pairs
            .first()
            .and_then(|p| p.get("guidelineurl").cloned())
            .unwrap_or(Value::Null),
    };

    let seen = match on {
        DrugDay::Now(_) => None,
        DrugDay::Past(_, seen) => Some(seen),
    };
    let mut rows = medicines(&mut *conn, profile_id, scopes, on).await?;
    if let Some(seen) = seen {
        rows.retain(|m| str_of(m, "src_id").is_some_and(|src| seen.contains(src)));
    }
    // medicines and supplements alike (v0.3); each row below says which kind it is
    let meds: Vec<&Map<String, Value>> = rows.iter().collect();
    let currently_taking = if has_records {
        json!(meds.iter().any(|m| med_drug(&pack, m).as_deref() == Some(&key)))
    } else {
        Value::Null
    };

    let mut not_assessed: Vec<String> = Vec::new();
    let mut pgx = Vec::new();
    let mut findings: Vec<(String, Finding)> = Vec::new();
    // DPWG rows of each kept finding's own drug_guidance (the genome crate keeps only this drug's), by the
    // finding's place in `findings`, and the source of their text
    let mut file_guidance = Vec::new();
    let mut dpwg = BTreeSet::new();
    let mut negative_marker = false;
    let mut disagree: Vec<String> = Vec::new();
    // the other genes for which the files give different results
    let mut pgx_disagree: Vec<String> = Vec::new();
    // by place in `findings`: the results whose usual-dose text from CPIC, or from the file, is not quoted, and
    // the CPIC texts quoted for each result
    let mut held: BTreeSet<usize> = BTreeSet::new();
    let mut held_dpwg: BTreeSet<usize> = BTreeSet::new();
    // the results of which nothing says whether the usual dose or another one applies
    let mut unclear: BTreeSet<usize> = BTreeSet::new();
    let mut quoted: BTreeMap<usize, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut inconsistent = false;
    let markers = drug_id.as_deref().map(|id| hla_markers(snap, id)).unwrap_or_default();
    let finding =
        |findings: &[(String, Finding)], gene: &str| findings.iter().find(|(g, _)| g == gene).map(|(_, f)| f.clone());
    if has_genome && !pairs.is_empty() {
        if let Some(id) = &drug_id {
            let raws = genome::pgx_for_drug(&mut *conn, profile_id, id, as_of).await?;
            for gene in &genes {
                let results: Vec<(&Value, Finding)> = if let Some(marker) = markers.get(gene).and_then(BTreeSet::first)
                {
                    let call = marker_call(&raws, gene, marker);
                    let Some(raw) = call.row else {
                        let line = if call.ambiguous || (call.unknown && !call.negative) {
                            own_text("drug.na.hla_unknown", lang)?.replace("{marker}", marker)
                        } else if call.negative {
                            own_text("drug.na.hla_low_confidence", lang)?.replace("{marker}", marker)
                        } else {
                            t("drug.na.gene", &[("gene", P::from(marker))])?
                        };
                        not_assessed.push(line);
                        continue;
                    };
                    negative_marker |= !call.positive;
                    if call.positive && call.negative {
                        disagree.push(marker.clone());
                    }
                    let mut f = Finding::from_value(raw);
                    f.phenotype = Some(format!(
                        "{marker} {}",
                        if call.positive { "positive" } else { "negative" }
                    ));
                    vec![(raw, f)]
                } else {
                    let mut results: Vec<(&Value, Finding)> = Vec::new();
                    for raw in raws.iter().filter(|r| {
                        if r["gene"] != *gene || gene.starts_with("HLA-") {
                            return false;
                        }
                        let stored = r["call_state"].as_str();
                        let unread = if key == "phenytoin" && gene == "CYP2C9" {
                            ownhealth_genome::unread_cyp2c9(stored, &r["value"])
                        } else {
                            ownhealth_genome::is_unread(stored)
                        };
                        r.get("status").is_none_or(|s| s == "found") && !unread
                    }) {
                        let f = Finding::from_value(raw);
                        let result = pgx_result(gene, &f);
                        if !results.iter().any(|(_, o)| pgx_result(gene, o) == result) {
                            results.push((raw, f));
                        }
                    }
                    if results.is_empty() {
                        // A missing gene is CPIC No Result, never an empty phenotype.
                        not_assessed.push(t("drug.na.gene", &[("gene", P::from(gene))])?);
                        continue;
                    }
                    if any_differ(&results.iter().map(|(_, f)| pgx_result(gene, f)).collect::<Vec<_>>()) {
                        // the normal results last, in an order that no import date moves
                        let usual = |f: &Finding| is_standard_dosing(&pack, gene, &Person::of(f));
                        results.sort_by_cached_key(|(_, f)| (usual(f), confidence_rank(f), pgx_result(gene, f)));
                        pgx_disagree.push(gene.clone());
                    } else {
                        results.truncate(1);
                    }
                    results
                };
                for (raw, f) in results {
                    for d in raw["guidance"].as_array().into_iter().flatten() {
                        if d["source"] == "DPWG" {
                            file_guidance.push((
                                findings.len(),
                                d.clone(),
                                raw["guidance_src"].as_str().map(str::to_string),
                            ));
                        }
                    }
                    pgx.push(json!({
                        "gene": gene,
                        "diplotype": f.diplotype,
                        "phenotype": f.phenotype,
                        "activity_score": f.activity_score.as_ref().map(num),
                        "evidence": f.evidence,
                        "confidence": f.confidence,
                        "call_state": f.call_state,
                        "cpic_level": level.get(gene),
                        "stale": raw["stale"],
                        "src": f.src,
                    }));
                    findings.push((gene.clone(), f));
                }
            }
        }
    } else if has_genome && pairs.is_empty() {
        not_assessed.push(t("drug.na.no_pair", &[("drug", P::from(&key))])?);
    }

    // phenoconversion (needs genome and records)
    let empty = Map::new();
    let rule = pack
        .phenoconversion
        .get("rule")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let rule_gene = rule.get("gene").map(text);
    let mut phenoconversion: Vec<Map<String, Value>> = Vec::new();
    // by the place of the finding in `findings`: files that disagree have one for each result
    let mut functional: HashMap<usize, Person> = HashMap::new();
    if has_genome && has_records {
        for gene in &genes {
            let inh = inhibitors(&pack, gene, &meds);
            let Some(&(strength, med)) = inh.first() else { continue };
            let mut results: Vec<Option<(usize, &Finding)>> = findings
                .iter()
                .enumerate()
                .filter(|(_, (g, _))| g == gene)
                .map(|(at, (_, f))| Some((at, f)))
                .collect();
            // one line is enough where nothing is computed
            if results.is_empty() || rule_gene.as_deref() != Some(gene.as_str()) {
                results = vec![results.first().copied().flatten()];
            }
            for result in results {
                let f = result.map(|(_, f)| f);
                let is_rule_gene = rule_gene.as_deref() == Some(gene.as_str());
                let mut entry = Map::new();
                entry.insert("gene".into(), json!(gene));
                entry.insert("by".into(), json!(med_label(med)));
                entry.insert("inhibitor_strength".into(), json!(strength));
                entry.insert("computed".into(), json!(false));
                entry.insert("functional_phenotype".into(), Value::Null);
                entry.insert("activity_score".into(), Value::Null);
                entry.insert("activity_score_functional".into(), Value::Null);
                entry.insert(
                    "rule".into(),
                    if is_rule_gene {
                        rule.get("id").cloned().unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    },
                );
                entry.insert(
                    "basis".into(),
                    pack.phenoconversion
                        .get("inhibitors_cite")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                entry.insert("src".into(), med.get("src_id").cloned().unwrap_or(Value::Null));
                let strength_txt = t(&format!("strength.{strength}"), &[])?;
                let score = f.and_then(|f| f.activity_score);
                if let (true, Some((at, f)), Some(score)) = (is_rule_gene, result, score) {
                    let mult = dec(rule.get("multipliers").and_then(|m| m.get(strength)))
                        .ok_or_else(|| Error::Invalid(format!("no multiplier for {strength}")))?;
                    let fscore = score * mult;
                    let fphen = band(&pack, fscore);
                    entry.insert("computed".into(), json!(true));
                    entry.insert("functional_phenotype".into(), json!(fphen));
                    entry.insert("activity_score".into(), json!(num(&score)));
                    entry.insert("activity_score_functional".into(), json!(score_key(&fscore)));
                    entry.insert(
                        "text".into(),
                        json!(t(
                            "drug.pheno.computed",
                            &[
                                ("by", P::from(med_label(med))),
                                ("strength", P::from(&strength_txt)),
                                ("score", P::from(num(&score))),
                                ("score_functional", P::from(score_key(&fscore))),
                                (
                                    "functional_phenotype",
                                    P::from(words(fphen.as_deref().unwrap_or(NO_RESULT), lang))
                                ),
                                (
                                    "phenotype",
                                    P::from(words(f.phenotype.as_deref().unwrap_or(NO_RESULT), lang))
                                ),
                            ],
                        )?),
                    );
                    entry.insert("based_on".into(), json!([f.src, med.get("src_id")]));
                    if let Some(fp) = fphen
                        && norm_value(gene, Some(&fp)) != norm_value(gene, f.phenotype.as_deref())
                    {
                        functional.insert(
                            at,
                            Person {
                                phenotype: Some(fp),
                                activity_score: Some(fscore),
                            },
                        );
                    }
                } else if is_rule_gene {
                    entry.insert(
                        "text".into(),
                        json!(t(
                            "drug.pheno.no_score",
                            &[("by", P::from(med_label(med))), ("strength", P::from(&strength_txt))]
                        )?),
                    );
                } else {
                    entry.insert(
                        "text".into(),
                        json!(t(
                            "drug.pheno.not_computed",
                            &[
                                ("by", P::from(med_label(med))),
                                ("strength", P::from(&strength_txt)),
                                ("gene", P::from(gene))
                            ],
                        )?),
                    );
                }
                if !phenoconversion.contains(&entry) {
                    phenoconversion.push(entry);
                }
            }
        }
    }

    // guidance, verbatim from the CPIC snapshot
    let mut guidance: Vec<Value> = Vec::new();
    if let (false, Some(drug_id)) = (findings.is_empty(), drug_id.as_deref()) {
        // One reading for each result: files that disagree on a gene give several, and a text names the result it
        // rests on.
        let mut readings: Vec<Vec<usize>> = vec![Vec::new()];
        for gene in &genes {
            let results: Vec<usize> = (0..findings.len()).filter(|&at| findings[at].0 == *gene).collect();
            if !results.is_empty() {
                readings = readings
                    .iter()
                    .flat_map(|base| results.iter().map(move |&at| [base.as_slice(), &[at]].concat()))
                    .collect();
            }
        }
        let unknown_hla = finding(&findings, "HLA-B").is_none();
        // the phenotype that a CYP2C9 score stands for, by the source of the result
        let mut dose_phenotype: HashMap<Option<String>, &str> = HashMap::new();
        let mut variants = Vec::new();
        for (n, reading) in readings.iter().enumerate() {
            let person: HashMap<String, Person> = reading
                .iter()
                .map(|&at| (findings[at].0.clone(), Person::of(&findings[at].1)))
                .collect();
            let mut both = person.clone();
            both.extend(
                reading
                    .iter()
                    .filter_map(|at| Some((findings[*at].0.clone(), functional.get(at)?.clone()))),
            );
            let converted = reading.iter().any(|at| functional.contains_key(at));
            variants.push(("genotype", n, person));
            if converted {
                variants.push(("functional", n, both));
            }
        }
        // the place in `findings` of the result that a reading has for a gene
        let at_of = |n: usize, gene: &str| readings[n].iter().copied().find(|&at| findings[at].0 == gene);
        let via = phenoconversion
            .iter()
            .find(|p| p.get("computed") == Some(&json!(true)))
            .and_then(|p| p.get("src").and_then(Value::as_str).map(str::to_string));
        let mut suppressed_guidance = false;
        let mut answers: Vec<Answer> = Vec::new();
        for (kind, reading, values) in variants {
            let mut odd = false;
            let mut rows = guidance_for(snap, drug_id, &values);
            let mut read = values.clone();
            // a positive marker keeps its text when another gene's result fits no CPIC row: the row for the
            // marker without that gene answers, and the gene is named. A negative one gets no such text
            if rows.is_empty() && has_positive_marker(&values) {
                read.retain(|g, _| g.starts_with("HLA-"));
                rows = guidance_for(snap, drug_id, &read);
                for (gene, p) in values
                    .iter()
                    .filter(|(g, _)| !rows.is_empty() && !read.contains_key(*g))
                {
                    let phenotype = P::from(words(p.phenotype.as_deref().unwrap_or(NO_RESULT), lang));
                    let line = t("drug.na.no_rec", &[("gene", P::from(gene)), ("phenotype", phenotype)])?;
                    if !not_assessed.contains(&line) {
                        not_assessed.push(line);
                    }
                }
            }
            if !markers.is_empty() && !rows.is_empty() {
                let ids = hla_recommendations()?;
                let cyp = read.get("CYP2C9");
                let scored = cyp.is_some_and(|p| p.activity_score.is_some());
                let supplied = cyp.and_then(|p| p.phenotype.as_deref());
                odd = scored
                    && supplied.is_some()
                    && rows
                        .iter()
                        .any(|r| norm_value("CYP2C9", cyp_phenotype(r)) != norm_value("CYP2C9", supplied));
                inconsistent |= odd;
                let has = |group: &[u64]| {
                    rows.iter().any(|r| {
                        r.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| group.contains(&id))
                    })
                };
                // Intermediate without a score matches both 1.5 and 1.0.
                if !scored && has(&ids.standard) && has(&ids.dose_change) {
                    let line = own_text("drug.na.cyp_score", lang)?;
                    if !not_assessed.contains(&line) {
                        not_assessed.push(line);
                    }
                    unclear.extend(at_of(reading, "CYP2C9"));
                    rows.clear();
                } else {
                    rows.retain(|r| {
                        let unknown = r.get("lookupkey").and_then(Value::as_object).is_some_and(|lookup| {
                            lookup.iter().any(|(g, key)| g.starts_with("HLA-") && key == NO_RESULT)
                        });
                        let Some(id) = r.get("id").and_then(Value::as_u64) else {
                            return false;
                        };
                        ids.positive.contains(&id)
                            || ids.dose_change.contains(&id)
                            || (!unknown && !odd && (ids.standard.contains(&id) || ids.no_recommendation.contains(&id)))
                    });
                }
                if scored
                    && kind == "genotype"
                    && let Some(phenotype) = rows.iter().find_map(|r| {
                        let id = r.get("id")?.as_u64()?;
                        if ids.dose_change.contains(&id) {
                            cyp_phenotype(r)
                        } else {
                            None
                        }
                    })
                {
                    dose_phenotype.insert(
                        at_of(reading, "CYP2C9").and_then(|at| findings[at].1.src.clone()),
                        phenotype,
                    );
                }
                suppressed_guidance |= rows.is_empty();
            }
            answers.push(Answer {
                kind,
                reading,
                read,
                odd,
                rows,
            });
        }
        let standard = &hla_recommendations()?.standard;
        let usual_texts = usual_texts(&pack, snap, drug_id);
        let is_usual = |r: &Map<String, Value>| {
            if markers.is_empty() {
                usual_texts.contains(&population_and_text(r))
            } else {
                r.get("id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| standard.contains(&id))
            }
        };
        // Whether every reading leads to a usual-dose text, and to no other, for this population. A reading that a
        // medicine does not change answers with its genotype.
        let usual_for_all = |kind: &str, population: Option<&Value>| {
            (0..readings.len()).all(|n| {
                let of = |k: &str| answers.iter().find(|a| a.reading == n && a.kind == k);
                let rows = of(kind)
                    .or_else(|| of("genotype"))
                    .map(|a| a.rows.as_slice())
                    .unwrap_or_default();
                let mut rows = rows.iter().filter(|r| r.get("population") == population).peekable();
                rows.peek().is_some() && rows.all(|r| is_usual(r))
            })
        };
        let mut seen: BTreeSet<(String, String, String, String)> = BTreeSet::new();
        for Answer {
            kind,
            reading,
            read,
            odd,
            rows,
        } in &answers
        {
            for &r in rows {
                let lookup: BTreeSet<&String> = r
                    .get("lookupkey")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().collect())
                    .unwrap_or_default();
                // the results of a disagreement that this text rests on
                let differing: BTreeMap<&str, usize> = lookup
                    .iter()
                    .filter(|g| pgx_disagree.contains(**g) && read.contains_key(**g))
                    .filter_map(|g| Some((g.as_str(), at_of(*reading, g)?)))
                    .collect();
                // While the files disagree, the text for the usual dose is quoted only when every result leads to it.
                if !differing.is_empty() && is_usual(r) && !usual_for_all(kind, r.get("population")) {
                    held.extend(differing.values());
                    continue;
                }
                for &at in differing.values() {
                    quoted.entry(at).or_default().insert(population_and_text(r));
                }
                let phen = lookup
                    .iter()
                    .map(|g| {
                        // a lookup by activity score names no phenotype on the finding: the row's own
                        // phenotype for the gene says what the score stands for
                        let term = if *odd && g.as_str() == "CYP2C9" {
                            cyp_phenotype(r)
                        } else {
                            read.get(*g).and_then(|p| p.phenotype.as_deref()).or_else(|| {
                                read.get(*g)?;
                                r.get("phenotypes")?
                                    .get(g.as_str())?
                                    .as_str()
                                    .filter(|s| !s.trim().is_empty())
                            })
                        };
                        format!("{g} {}", words(term.unwrap_or(NO_RESULT), lang))
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                let applies = t(&format!("drug.applies.{kind}"), &[("phenotype", P::from(phen))])?;
                let population = r.get("population").map(text).unwrap_or_else(|| "None".into());
                let quote = r.get("drugrecommendation").map(text).unwrap_or_default();
                let levels: BTreeSet<&str> = lookup
                    .iter()
                    .filter_map(|g| level.get(*g).map(String::as_str))
                    .filter(|l| !l.is_empty())
                    .collect();
                let levels = levels.into_iter().collect::<Vec<_>>().join("/");
                let mut based_on: Vec<String> = lookup
                    .iter()
                    .filter(|g| read.contains_key(**g))
                    .filter_map(|g| at_of(*reading, g).and_then(|at| findings[at].1.src.clone()))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                if *kind == "functional"
                    && let Some(v) = &via
                {
                    based_on.push(v.clone());
                }
                // One text for two results of a disagreement is quoted for each; otherwise once.
                let results: BTreeMap<&str, &Option<String>> =
                    differing.iter().map(|(g, at)| (*g, &findings[*at].1.src)).collect();
                if !seen.insert((kind.to_string(), population, quote, format!("{results:?}"))) {
                    continue;
                }
                let pop = r
                    .get("population")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty());
                let mut entry = json!({
                    "source": "CPIC",
                    "level": if levels.is_empty() { Value::Null } else { json!(levels) },
                    "strength": r.get("classification"),
                    "applies_to": applies,
                    "population": pop,
                    "quote": r.get("drugrecommendation"),
                    "url": url,
                    "recommendation_id": r.get("id"),
                    "origin": "cpic_snapshot",
                    "license": "CC0-1.0",
                    "based_on": based_on,
                });
                // the least confident of the results that the files disagree on
                if let Some(f) = differing
                    .values()
                    .map(|at| &findings[*at].1)
                    .max_by_key(|f| confidence_rank(f))
                {
                    entry["confidence"] = f.confidence.clone();
                    entry["results"] = json!(results);
                }
                guidance.push(entry);
            }
        }
        let cpic_empty = guidance.is_empty();
        // In guarded cases a free-text quote needs an explicit phenotype
        // supported by the lookup. Never infer its meaning from its wording.
        let guarded = key == "phenytoin" && (unknown_hla || inconsistent);
        // The file's own text for a normal result, or for one whose CPIC text is held back or unclear, waits too
        // when the files disagree: nothing says which dose it means.
        let normal = |at: usize| is_standard_dosing(&pack, &findings[at].0, &Person::of(&findings[at].1));
        let waits: BTreeSet<usize> = (0..findings.len())
            .filter(|at| pgx_disagree.contains(&findings[*at].0))
            .filter(|&at| {
                let mut others = (0..findings.len()).filter(|&o| findings[o].0 == findings[at].0);
                unclear.contains(&at)
                    || (held.contains(&at) && !quoted.contains_key(&at))
                    || (normal(at) && others.any(|o| !normal(o)))
            })
            .collect();
        for (at, entry, text_src) in &file_guidance {
            let (gene, f) = &findings[*at];
            let mut phenotype = f.phenotype.as_deref();
            // the text was picked by the score, so a result without a phenotype is read by its score here too
            if key == "phenytoin" && gene == "CYP2C9" && phenotype.is_none() {
                phenotype = score_of(f).and_then(|score| scored_as(gene, score));
            }
            if guarded {
                if entry["phenotype"].as_str().is_none() {
                    continue;
                }
                match gene.as_str() {
                    "CYP2C9" if dose_phenotype.contains_key(&f.src) => phenotype = dose_phenotype.get(&f.src).copied(),
                    "HLA-B" if phenotype.is_some_and(|p| p.ends_with(" positive")) => {}
                    _ => continue,
                }
            }
            let Some(d) = dpwg_row(gene, phenotype, entry) else {
                continue;
            };
            if waits.contains(at) {
                held_dpwg.insert(*at);
                continue;
            }
            dpwg.insert(gene.as_str());
            let phen = format!("{gene} {}", words(phenotype.unwrap_or(NO_RESULT), lang));
            // the source of the result, then the one of the text when another file gave it
            let mut based_on: Vec<&str> = f.src.as_deref().into_iter().collect();
            based_on.extend(text_src.as_deref().filter(|s| f.src.as_deref() != Some(*s)));
            let mut row = json!({
                "source": "DPWG",
                "level": d["level"],
                "strength": null,
                "applies_to": t("drug.applies.genotype", &[("phenotype", P::from(phen))])?,
                "population": null,
                "quote": d["quote"],
                "url": d["url"],
                "recommendation_id": null,
                "origin": "genome_facts",
                "license": null,
                "based_on": based_on,
            });
            if pgx_disagree.contains(gene) {
                row["confidence"] = f.confidence.clone();
                row["results"] = json!({ gene: f.src });
            }
            guidance.push(row);
        }
        // Withheld text is still in the file. The HLA or score note explains its omission.
        let mut uncovered: Vec<&str> = pgx
            .iter()
            .filter_map(|p| p["gene"].as_str())
            .filter(|g| !dpwg.contains(g) && !held_dpwg.iter().any(|&at| findings[at].0 == *g))
            .filter(|g| !guarded || !file_guidance.iter().any(|(at, ..)| findings[*at].0 == *g))
            .collect();
        uncovered.dedup();
        if !uncovered.is_empty() {
            not_assessed.push(own_text("drug.na.dpwg", lang)?.replace("{genes}", &uncovered.join(", ")));
        }
        if cpic_empty && !suppressed_guidance {
            if key == "warfarin" {
                not_assessed.push(t("drug.na.warfarin", &[])?);
            } else {
                for (_, (gene, f)) in findings.iter().enumerate().filter(|(at, _)| !held.contains(at)) {
                    let line = t(
                        "drug.na.no_rec",
                        &[
                            ("gene", P::from(gene)),
                            (
                                "phenotype",
                                P::from(words(f.phenotype.as_deref().unwrap_or(NO_RESULT), lang)),
                            ),
                        ],
                    )?;
                    if !not_assessed.contains(&line) {
                        not_assessed.push(line);
                    }
                }
            }
        }
    }

    for &at in held.union(&held_dpwg) {
        pgx[at]["usual_dose_not_quoted"] = json!(true);
    }

    // current medications, each with how it relates to this drug
    let mut current = Vec::new();
    for &m in &meds {
        let k = med_drug(&pack, m);
        let (mut relation, mut relation_text) = ("not_assessed".to_string(), t("drug.relation.not_assessed", &[])?);
        if k.as_deref() == Some(&key) {
            relation = "same_drug".into();
            relation_text = t("drug.relation.same", &[])?;
        } else {
            for gene in &genes {
                if let Some(&(hit, _)) = inhibitors(&pack, gene, &[m]).first() {
                    relation = format!("inhibitor:{gene}:{hit}");
                    let strength = t(&format!("strength.{hit}"), &[])?;
                    relation_text = t(
                        "drug.relation.inhibitor",
                        &[("gene", P::from(gene)), ("strength", P::from(strength))],
                    )?;
                    break;
                }
            }
        }
        current.push(json!({
            "name": med_label(m),
            "kind": m.get("kind"),
            "since": m.get("started"),
            "relation": relation,
            "relation_text": relation_text,
            "src": m.get("src_id"),
        }));
    }

    let mut labs = Vec::new();
    if has_labs {
        for (group, item) in labs_of(&pack, &key) {
            let ev = evaluate_lab(&mut *conn, profile_id, as_of, &pack, on.known_at(), &group, seen).await?;
            let marker = ev.marker(&group);
            let p = marker.and_then(|m| m.latest());
            let reason = match item.get("reason") {
                Some(Value::Object(r)) => r.get(lang).cloned().unwrap_or(Value::Null),
                Some(other) => other.clone(),
                None => Value::Null,
            };
            labs.push(json!({
                "name": pack.name(&group, lang),
                "alias_group": group,
                "value": p.map(|p| p.shown()),
                "unit": p.and_then(|p| p.unit.clone()),
                "date": p.map(|p| iso(p.date)),
                "flag": p.and_then(|p| p.flag.clone()),
                "status": marker.map_or("nodata", |m| m.status),
                "stale": marker.is_some_and(|m| m.stale),
                "reason": reason,
                "src": p.map(|p| p.src.clone()),
            }));
        }
    }

    not_assessed.push(t("drug.na.ddi", &[])?);
    let retrieved = snap.get("retrieved").map(text).unwrap_or_default();
    let mut limitations = vec![t("drug.lim.snapshot", &[("date", P::from(&retrieved))])?];
    // said for every past day, whether or not something changed since
    if matches!(on, DrugDay::Past(..)) {
        limitations.push(own_text("drug.lim.past_day", lang)?);
    }
    if !phenoconversion.is_empty() {
        limitations.push(t("drug.lim.phenoconversion", &[])?);
    }
    if negative_marker {
        limitations.push(own_text("drug.lim.hla_visibility", lang)?);
    }
    if !dpwg.is_empty() {
        limitations.push(own_text("drug.lim.dpwg", lang)?);
    }
    if inconsistent {
        limitations.push(own_text("drug.lim.cyp_conflict", lang)?);
    }
    if !disagree.is_empty() {
        limitations.push(own_text("drug.lim.conflict", lang)?.replace("{markers}", &disagree.join(", ")));
    }
    if !pgx_disagree.is_empty() {
        limitations.push(own_text("drug.lim.pgx_conflict", lang)?.replace("{genes}", &pgx_disagree.join(", ")));
    }
    // A different result is one thing, a different recommendation another: say which it is.
    let (mut same, mut other) = (Vec::new(), Vec::new());
    for gene in &pgx_disagree {
        let results = || findings.iter().enumerate().filter(|(_, (g, _))| g == gene);
        // an unclear result has no text, which says nothing about the others
        let unsure = results().any(|(at, _)| unclear.contains(&at));
        let known: Vec<_> = results()
            .filter(|(at, _)| !unclear.contains(at))
            .map(|(at, _)| quoted.get(&at))
            .collect();
        if results().any(|(at, _)| held.contains(&at)) || known.iter().any(|t| *t != known[0]) {
            other.push(gene.as_str());
        } else if !unsure && known.first().is_some_and(Option::is_some) {
            same.push(gene.as_str());
        }
    }
    for (key, genes) in [("drug.lim.pgx_other_text", other), ("drug.lim.pgx_same_text", same)] {
        if !genes.is_empty() {
            limitations.push(own_text(key, lang)?.replace("{genes}", &genes.join(", ")));
        }
    }
    // CPIC rows only: a DPWG row has no population and is not one more indication
    let populations: BTreeSet<String> = guidance
        .iter()
        .filter(|g| g["source"] == "CPIC")
        .map(|g| g["population"].to_string())
        .collect();
    if populations.len() > 1 {
        limitations.push(t("drug.lim.indication", &[])?);
    }
    let codes: BTreeSet<String> = meds
        .iter()
        .filter(|m| med_drug(&pack, m).as_deref() == Some(&key))
        .filter(|m| m.get("code").is_some_and(crate::pack::truthy))
        .map(|m| {
            format!(
                "{}:{}",
                m.get("code_system").map(text).unwrap_or_else(|| "None".into()),
                m.get("code").map(text).unwrap_or_default()
            )
        })
        .collect();
    Ok(json!({
        "drug": {
            "name": capitalize(&key),
            "query": drug,
            "cpic_drug_id": drug_id,
            "codes_as_received": codes,
            "currently_taking": currently_taking,
            "genes": genes,
        },
        "pgx": pgx,
        "phenoconversion": phenoconversion,
        "current_medications_relevant": current,
        "relevant_labs": labs,
        "guidance": guidance,
        "not_assessed": not_assessed,
        "limitations": limitations,
        "withheld": {"by_scope": by_scope},
        "db_versions": {"cpic": retrieved, "cpic_sha256": crate::pack::cpic_snapshot_sha256()},
        "notice": t("drug.notice", &[])?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two rows that differ only in the spelling of a phenotype have one text. Other words are another text.
    #[test]
    fn one_text_in_two_spellings_is_one_text() {
        let row = |text: &str| {
            let row = json!({"population": "adults", "drugrecommendation": text});
            population_and_text(row.as_object().unwrap_or(&Map::new()))
        };
        let made_up = row("A made-up text for a Poor Metabolizer.");
        assert_eq!(row("A made-up text for a poor metaboliser."), made_up, "one text");
        assert_ne!(row("A made-up text for a Normal Metaboliser."), made_up);
    }

    /// A name the table does not know gets the size of the table and the nearest names: a typo or a
    /// Spanish spelling one letter off, never a far guess, and nothing for a drug that is simply not
    /// in it (paracetamol has no CPIC guidance).
    #[test]
    fn an_unknown_drug_gets_near_names_and_the_table_size() -> Result<()> {
        let pack = load_pack()?;
        let (size, near) = unknown_drug_help(&pack, "omeprasol");
        assert_eq!(size, pack.drugs.len());
        assert!(size > 30, "{size}");
        assert_eq!(near.first().map(String::as_str), Some("omeprazol"));
        let (_, near) = unknown_drug_help(&pack, "Clopidogrell 75 mg");
        assert_eq!(near, ["clopidogrel"]);
        let (_, near) = unknown_drug_help(&pack, "simva");
        assert_eq!(near, ["simvastatin"]);
        assert!(unknown_drug_help(&pack, "paracetamol").1.is_empty());
        assert!(unknown_drug_help(&pack, "paracetamolx").1.is_empty());
        assert_eq!(distance("abc", "acb"), 1);
        Ok(())
    }

    /// A name of only spaces suggests nothing, even beside a one-letter name in the table, and still
    /// says the table's size.
    #[test]
    fn an_empty_drug_name_gets_no_suggestions() -> Result<()> {
        let mut pack = (*load_pack()?).clone();
        pack.drugs.insert("x".into(), serde_json::json!([]));
        assert_eq!(unknown_drug_help(&pack, "   "), (pack.drugs.len(), Vec::new()));
        assert_eq!(unknown_drug_help(&pack, "y").1, ["x"]);
        Ok(())
    }

    #[test]
    fn the_shipped_names_hold_the_table_and_the_snapshot() -> Result<()> {
        for name in ["warfarin", "coumadin", "black pepper extract"] {
            assert!(is_shipped_name(name), "{name}");
        }
        for name in ["", "Warfarin", "warfarin ", "black pepper", "syntheticol"] {
            assert!(!is_shipped_name(name), "{name}");
        }
        let ids = drug_ids(cpic_snapshot()?);
        assert!(!ids.is_empty());
        for name in ids.keys() {
            assert!(is_shipped_name(name), "{name}");
        }
        Ok(())
    }

    /// The texts beside the pack pass the cited-file checks: version, https cite, es and en, wording.
    #[test]
    fn own_texts_are_a_cited_file_in_both_languages() -> Result<()> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/rules/check_drug.yaml");
        let file = crate::cited::load(&path)?;
        assert_eq!(file.version, "check_drug 0.1.0");
        for key in [
            "drug.na.dpwg",
            "drug.lim.dpwg",
            "drug.lim.conflict",
            "drug.lim.pgx_conflict",
            "drug.lim.pgx_other_text",
            "drug.lim.pgx_same_text",
            "drug.lim.cyp_conflict",
            "drug.lim.hla_visibility",
            "drug.lim.past_day",
            "drug.na.cyp_score",
            "drug.na.hla_unknown",
            "drug.na.hla_low_confidence",
        ] {
            for lang in ownhealth_core::langs::LANGS {
                assert!(!own_text(key, lang)?.is_empty(), "{key} {lang}");
            }
        }
        assert!(own_text("drug.na.missing", "en").is_err());
        Ok(())
    }

    /// The check keeps one row per gene. That holds while CPIC ties a drug to one marker of an HLA gene.
    #[test]
    fn cpic_ties_a_drug_to_one_marker_of_an_hla_gene() -> Result<()> {
        let snap = cpic_snapshot()?;
        let mut all = BTreeMap::new();
        for p in arr(snap, "pairs").filter(|p| str_of(p, "genesymbol").is_some_and(|g| g.starts_with("HLA-"))) {
            let (drug, gene) = (
                str_of(p, "drugname").unwrap_or_default(),
                str_of(p, "genesymbol").unwrap_or_default(),
            );
            let id = drug_ids(snap)
                .get(drug)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let own = hla_markers(snap, &id).remove(gene).unwrap_or_default();
            all.insert(format!("{drug} {gene}"), own.into_iter().collect::<Vec<_>>());
        }
        let one = |m: &str| vec![m.to_string()];
        let want = [
            ("abacavir HLA-B", one("HLA-B*57:01")),
            ("allopurinol HLA-B", one("HLA-B*58:01")),
            ("carbamazepine HLA-A", one("HLA-A*31:01")),
            ("carbamazepine HLA-B", one("HLA-B*15:02")),
            ("phenytoin HLA-B", one("HLA-B*15:02")),
        ];
        assert_eq!(all, BTreeMap::from(want.map(|(k, v)| (k.to_string(), v))));
        Ok(())
    }

    /// pgx_phenoconversion.yaml lists exactly the rows of the pinned FDA table, per gene and strength,
    /// and every drug in it has a name the drug check knows.
    #[test]
    fn the_inhibitor_lists_are_the_pinned_fda_table() -> Result<()> {
        const TSV: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../data/rules/pack/fda_cyp_inhibitors.tsv"
        ));
        let mut rows = TSV.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty());
        let header = rows.next().unwrap_or_default();
        assert!(header.starts_with("Drug\tGene\tStrength\t"), "{header}");
        let mut want: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
        for row in rows {
            let cols: Vec<&str> = row.split('\t').collect();
            assert!(cols.len() == 6 && ["strong", "moderate"].contains(&cols[2]), "{row}");
            want.entry(cols[1].into())
                .or_default()
                .entry(cols[2].into())
                .or_default()
                .insert(cols[0].into());
        }
        let pack = load_pack()?;
        let got: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> =
            serde_json::from_value(pack.phenoconversion.get("inhibitors").cloned().unwrap_or(Value::Null))
                .map_err(|e| Error::Invalid(e.to_string()))?;
        assert_eq!(
            got, want,
            "regenerate the inhibitors block of pgx_phenoconversion.yaml from the TSV"
        );
        for drug in want.values().flat_map(|g| g.values()).flatten() {
            assert_eq!(
                drug_key(&pack, Some(drug)).as_deref(),
                Some(drug.as_str()),
                "{drug} needs a drugs.yaml entry"
            );
        }
        Ok(())
    }

    #[test]
    fn score_keys_print_like_python() {
        let d = |s: &str| num::parse(s).unwrap_or_default();
        assert_eq!(score_key(&(d("2.0") * d("0"))), "0.0");
        assert_eq!(score_key(&(d("2.0") * d("0.5"))), "1.0");
        assert_eq!(score_key(&d("1.25")), "1.25");
        assert_eq!(score_key(&d("100")), "100.0");
    }
}
