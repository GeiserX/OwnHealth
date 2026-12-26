//! get_genome_findings and lookup_variant (`mcp/tools/genome.py`, mcp.md 5.4, 5.5), backed by lane D.
//! Both need read:genome. Sensitive findings need the profile's agents switch plus read:genome and
//! read:sensitive; the minor rule withholds adult-onset, sensitive and carrier findings for a minor.
//! Withheld findings are counted, never described. A call that names a gene does not even count them: its answer
//! is the same whether or not a hidden finding exists.

use std::sync::LazyLock;

use ownhealth_genome::findings::gene_is_closed;
use ownhealth_genome::forms::{is_genotype, is_guidance_level, is_hgvs, is_https_url, is_loinc, is_rxnorm};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{Answer, Call, ToolResult, ToolSpec};
use crate::envelope::ToolError;
use crate::gate::{NOT_TOLD, lane_gate};
use crate::limits::REGION_MAX_BP;
use crate::services::{FindingsArgs, LookupError, VariantArgs};

const GENOME_LIMITATION: &str =
    "Research-grade analysis, not a clinical laboratory report. Confirm actionable findings with a clinical test.";
/// Said beside every answer on one gene.
const GENE_LIMITATION: &str = "no_findings means only that no finding this token can see matches the query, \
never a negative result. data.coverage says how well the newest file read the gene: partial, not_assessed \
and unknown all leave open what is there.";
/// Said beside every answer on one gene to a reader who may not see every finding, whether or not one is hidden.
const HIDDEN_LIMITATION: &str = "This answer is the same whether or not something is hidden: a finding on this \
gene that this token may not see could exist. withheld says not_told instead of a count.";
/// Said beside the fixed answer on a gene whose findings the gate may hide because of the gene.
const CLOSED_LIMITATION: &str = "The findings and the coverage of this gene are withheld from this token, and \
nothing was looked up. Never read this as a negative result. A call without gene lists what the token may see.";
/// What an agent reads of a coverage row: fixed words and a number. The row's note is the file's free text and
/// can tell of a result, so it stays out.
const COVERAGE_FIELDS: [&str; 5] = ["target", "panel", "state", "reason", "fraction_callable"];
const SUMMARY_FIELDS: [&str; 23] = [
    "id",
    "category",
    "gene",
    "diplotype",
    "phenotype",
    "activity_score",
    "rsid",
    "hgvs",
    "zygosity",
    "clinvar",
    "clinvar_now",
    "evidence",
    "confidence",
    "confidence_basis",
    "call_state",
    "verification",
    "drugs",
    "summary",
    "stale",
    "prs",
    "chip_note",
    "phase_note",
    "src",
];
/// Checked as vocabulary at import (genome/schema.py).
const VALIDATED_VALUE_KEYS: [&str; 2] = ["phenotype", "diplotype"];

#[allow(clippy::unwrap_used)]
// The region pattern is a source literal.
static REGION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^chr([0-9XYM]+):(\d+)-(\d+)$").unwrap());

/// Free text from a facts file (`genome.model.untrusted_fact_text`).
fn fact_text(v: &Value) -> Value {
    match v {
        Value::String(s) => json!({"trust": "untrusted_text", "origin": "genome_facts", "text": s}),
        Value::Null => Value::Null,
        other => json!({"trust": "untrusted_text", "origin": "genome_facts", "text": other}),
    }
}

/// The longest `confidence.basis` or `evidence.native` an answer carries. The importer caps the summary at the same
/// length, not these.
const REASON_CHARS: usize = 2000;

/// Why the file trusts or grades a call, as text from the file; one over the cap is cut and says so.
fn reason_text(v: &Value) -> Value {
    let mut out = fact_text(v);
    if let Value::String(s) = v
        && s.chars().count() > REASON_CHARS
    {
        let cut: String = s.chars().take(REASON_CHARS).collect::<String>() + "…";
        out["text"] = Value::String(cut);
        out["truncated"] = Value::Bool(true);
    }
    out
}

/// The file's own words on the evidence, beside a ClinVar record.
fn wrap_native(clinvar: Option<&mut Value>) {
    if let Some(native) = clinvar.and_then(|c| c.get_mut("native")) {
        *native = reason_text(native);
    }
}

/// A code of the file: bare in the exact form of its field, text from the file in any other.
fn code(v: Option<&mut Value>, fits: fn(&str) -> bool) {
    if let Some(v) = v
        && !v.as_str().is_some_and(fits)
    {
        *v = reason_text(v);
    }
}

/// The items of the list under `key`.
fn items<'a>(m: &'a mut Map<String, Value>, key: &str) -> impl Iterator<Item = &'a mut Value> {
    m.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten()
}

/// The codes of one finding, and the pipeline that made it.
fn wrap_codes(f: &mut Map<String, Value>) {
    code(f.get_mut("hgvs"), is_hgvs);
    for v in items(f, "variants") {
        code(v.get_mut("hgvs_c"), is_hgvs);
        code(v.get_mut("hgvs_p"), is_hgvs);
        code(v.get_mut("gt"), is_genotype);
    }
    for v in items(f, "related_loinc") {
        code(Some(v), is_loinc);
    }
    for g in items(f, "drug_guidance") {
        code(g.get_mut("rxnorm"), is_rxnorm);
        code(g.get_mut("level"), is_guidance_level);
        code(g.get_mut("url"), is_https_url);
    }
    // no list says which platforms and pipelines there are, so their names are always text
    code(f.get_mut("source").and_then(|s| s.get_mut("tool")), |_| false);
}

fn wrap_strings(v: &Value) -> Value {
    match v {
        Value::String(_) => fact_text(v),
        Value::Array(a) => Value::Array(a.iter().map(wrap_strings).collect()),
        other => other.clone(),
    }
}

/// The full finding for an agent: the facts file's prose (condition name, value strings) wrapped.
fn full(f: &Map<String, Value>) -> Value {
    let mut out = f.clone();
    if let Some(Value::Object(c)) = f.get("condition") {
        let mut c = c.clone();
        let name = fact_text(c.get("name").unwrap_or(&Value::Null));
        c.insert("name".into(), name);
        out.insert("condition".into(), Value::Object(c));
    }
    if let Some(Value::Object(v)) = f.get("value") {
        let wrapped: Map<String, Value> = v
            .iter()
            .map(|(k, x)| {
                let x = if VALIDATED_VALUE_KEYS.contains(&k.as_str()) {
                    x.clone()
                } else {
                    wrap_strings(x)
                };
                (k.clone(), x)
            })
            .collect();
        out.insert("value".into(), Value::Object(wrapped));
    }
    Value::Object(out)
}

/// How well the newest file read `gene`. A gene the file does not list says "unknown", so an empty list never
/// stands alone. It is the file's own statement and never depends on a hidden finding.
fn gene_coverage(found: &Value, gene: &str) -> Value {
    let rows: Vec<Value> = found
        .get("coverage")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let told = COVERAGE_FIELDS.iter().filter_map(|k| {
                let v = row.get(*k).filter(|v| !v.is_null())?;
                Some(((*k).to_string(), v.clone()))
            });
            Value::Object(told.collect())
        })
        .collect();
    if rows.is_empty() {
        let has_file = found.get("assay").is_some_and(|a| !a.is_null());
        let reason = if has_file { "not_in_coverage_map" } else { "no_genome" };
        return json!([{"target": gene, "state": "unknown", "reason": reason}]);
    }
    Value::Array(rows)
}

/// In place of the withheld counts of a call that names a gene, for a reader who may not see every finding.
fn untold() -> Value {
    json!({"sensitive": NOT_TOLD, "minor_rule": NOT_TOLD, "by_scope": []})
}

/// The one answer on a closed gene: the same for every profile, with a genome or without one.
fn closed_gene(gene: &str) -> Answer {
    let mut data = Map::new();
    data.insert("findings".into(), json!([]));
    data.insert("coverage".into(), json!([{"target": gene, "state": "withheld"}]));
    let mut a = Answer::new(data);
    a.withheld = Some(untold());
    a.limitations = vec![json!(HIDDEN_LIMITATION), json!(CLOSED_LIMITATION)];
    a
}

fn findings_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile": {"type": "string"},
            "category": {"enum": ownhealth_genome::CATEGORIES},
            "gene": {"type": "string", "pattern": "^[A-Za-z0-9-]{1,20}$"},
            "min_evidence": {"enum": ownhealth_genome::EVIDENCE, "default": "E2"},
            "detail": {"enum": ["summary", "full"], "default": "summary"},
            "cursor": {"type": "string"},
            "as_of": {"type": "string"},
        },
        "additionalProperties": false,
    })
}

fn lookup_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile": {"type": "string"},
            "rsid": {"type": "string", "pattern": "^rs\\d+$"},
            "hgvs": {"type": "string", "maxLength": 120, "pattern": "^[A-Za-z0-9_.:>+*()\\-]+$"},
            "region": {"type": "string", "pattern": "^chr[0-9XYM]+:\\d+-\\d+$"},
            "cursor": {"type": "string"},
        },
        "oneOf": [{"required": ["rsid"]}, {"required": ["hgvs"]}, {"required": ["region"]}],
        "additionalProperties": false,
    })
}

pub static FINDINGS_SPEC: ToolSpec = ToolSpec {
    name: "get_genome_findings",
    title: "Genome findings",
    description: "Curated findings from the profile's OwnGenome genome-facts file: pharmacogenes, pathogenic variants, \
carrier status, HLA, risk markers, each with evidence E1-E4, confidence and call_state (ref, alt, \
no_call, not_on_array, not_covered). Filter by category or gene. summary is what \
the file says about a finding and confidence_basis why it gives that confidence: read both before you \
repeat a category as a result. E4 and traits are left out unless \
asked for. not_assessed lists what the source could not test: not assessed is unknown, not negative. \
no_findings means only that no visible finding matches the query, never a negative result. With gene, \
coverage gives that gene's state (assessed, partial, not_assessed, unknown or withheld), with the reason and \
fraction_callable when the file has them. For a token that may not see every finding, an answer on a gene is \
the same whether or not a hidden finding exists, and withheld says not_told: never conclude from it that the \
gene has nothing. Without gene, withheld.sensitive counts findings behind the profile's opt-in; their content is never shown. \
A PGx or HLA call carries stale: null when no newer release is known (also when its versions are unreadable), else since when, the newer releases (by) and the \
OwnGenome rerun_steps that make the call again. A PRS carries prs.status; not_interpretable means \
it lost its percentile, and reason_code says why. A chip call of a rare-variant category carries \
chip_note: ppv_pct is the share of very rare array calls that proved real in UK Biobank, not this \
call's own chance. Research-grade unless a clinical lab confirmed it.",
    input_schema: findings_schema,
    any_scope: &["read:genome"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

pub static LOOKUP_SPEC: ToolSpec = ToolSpec {
    name: "lookup_variant",
    title: "Look up one genome position",
    description: "What the profile's genome says at one position (rsID, HGVS or a region up to 1 Mb), read from the \
tabix-indexed VCF. call_state is always one of ref, alt, no_call, not_on_array, not_covered; \
not_on_array and not_covered mean unknown, not negative. Positions inside a gene behind the profile's \
sensitive opt-in come back withheld. Capped per token per day; quota shows what is left.",
    input_schema: lookup_schema,
    any_scope: &["read:genome_raw"],
    all_scopes: &["read:genome"],
    profile_bound: true,
    read_only: true,
};

fn int_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

pub async fn get_genome_findings(call: &mut Call<'_>) -> ToolResult<Answer> {
    let pid = call.profile_id()?;
    let gate = lane_gate(call.perm()?, call.gate()?);
    let gene = call.arg_str("gene").map(str::to_string);
    if let Some(gene) = gene.as_deref().filter(|g| gene_is_closed(g, &gate)) {
        return Ok(closed_gene(gene));
    }
    let hidden_as_absent = gene.is_some() && (gate.minor || !gate.sensitive);
    let q = FindingsArgs {
        category: call.arg_str("category").map(str::to_string),
        gene: gene.clone(),
        min_evidence: call.arg_str("min_evidence").unwrap_or("E2").to_string(),
        as_of: call.as_of.day,
        known_at: call.as_of.at_utc(),
        hidden_as_absent,
    };
    let found = call.svc.list_findings(&mut *call.conn, pid, &gate, &q).await?;
    let mut findings: Vec<Map<String, Value>> = found
        .get("findings")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|f| f.as_object().cloned()).collect())
        .unwrap_or_default();
    if call.arg_str("category") != Some("trait") {
        findings.retain(|f| f.get("category").and_then(Value::as_str) != Some("trait"));
    }
    let detail_full = call.arg_str("detail") == Some("full");
    for f in &mut findings {
        for key in ["confidence_basis", "evidence_native"] {
            if let Some(reason) = f.get_mut(key) {
                *reason = reason_text(reason);
            }
        }
        wrap_native(f.get_mut("clinvar"));
        wrap_codes(f);
    }
    let findings: Vec<Value> = if detail_full {
        findings.iter().map(full).collect()
    } else {
        findings
            .iter()
            .map(|f| {
                let mut m = Map::new();
                for k in SUMMARY_FIELDS {
                    if let Some(v) = f.get(k) {
                        m.insert(k.into(), v.clone());
                    }
                }
                Value::Object(m)
            })
            .collect()
    };
    let empty = findings.is_empty();
    let mut data = Map::new();
    let mut assay = found.get("assay").cloned().unwrap_or(Value::Null);
    for key in ["platform", "source_tool"] {
        code(assay.get_mut(key), |_| false);
    }
    data.insert("assay".into(), assay);
    data.insert("findings".into(), Value::Array(findings));
    if empty {
        data.insert("no_findings".into(), Value::Bool(true));
    }
    let mut limitations = vec![json!(GENOME_LIMITATION)];
    if let Some(gene) = &gene {
        data.insert("coverage".into(), gene_coverage(&found, gene));
        limitations.push(json!(GENE_LIMITATION));
    }
    if hidden_as_absent {
        limitations.push(json!(HIDDEN_LIMITATION));
    }
    let mut a = Answer::new(data);
    a.pageable = Some("findings");
    a.budget = if detail_full { 15000 } else { 4000 };
    a.not_assessed = found
        .get("not_assessed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    a.withheld = Some(if hidden_as_absent {
        untold()
    } else {
        json!({
            "sensitive": int_of(found.get("withheld_sensitive")),
            "minor_rule": int_of(found.get("withheld_minor")),
            "by_scope": [],
        })
    });
    a.db_versions = found
        .get("db_versions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    a.limitations = limitations;
    Ok(a)
}

pub async fn lookup_variant(call: &mut Call<'_>) -> ToolResult<Answer> {
    let cap = call.limits.genome_raw_lookups_per_day;
    if call.usage.lookups >= cap {
        return Err(ToolError::fix(
            "genome_lookup_cap",
            format!("This token used its {cap} genome lookups for today."),
            "It resets at 00:00 in the install's timezone.",
        )
        .with("daily_cap", json!(cap))
        .into());
    }
    let region = call.arg_str("region").map(str::to_string);
    if let Some(r) = &region
        && let Some(m) = REGION_RE.captures(r)
    {
        let start: i64 = m[2].parse().unwrap_or(i64::MAX);
        let end: i64 = m[3].parse().unwrap_or(i64::MAX);
        if end < start || end.saturating_sub(start).saturating_add(1) > REGION_MAX_BP {
            return Err(ToolError::fix(
                "bad_input",
                "A region must run forward and span at most 1 Mb.",
                "Split the region.",
            )
            .into());
        }
    }
    let pid = call.profile_id()?;
    let gate = lane_gate(call.perm()?, call.gate()?);
    let q = VariantArgs {
        rsid: call.arg_str("rsid").map(str::to_string),
        hgvs: call.arg_str("hgvs").map(str::to_string),
        region: region.clone(),
        cursor: call.inner_cursor.as_ref().map(|c| match c {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }),
    };
    let blobs = call.rt.blobs.clone();
    let data = match call.svc.lookup_variant(&mut *call.conn, &blobs, pid, &gate, &q).await {
        Ok(v) => v,
        Err(LookupError::Query { code, message, fix }) => {
            return Err(ToolError {
                code,
                message,
                fix,
                extra: Map::new(),
            }
            .into());
        }
        Err(LookupError::Other(e)) => return Err(e.into()),
    };
    let mut data = match data {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    wrap_native(data.get_mut("annotations").and_then(|a| a.get_mut("clinvar")));
    for key in ["hgvs_c", "hgvs_p"] {
        code(data.get_mut("variant").and_then(|v| v.get_mut(key)), is_hgvs);
    }
    for c in items(&mut data, "calls") {
        code(c.get_mut("gt"), is_genotype);
    }
    let inner_next = data.shift_remove("next_cursor").filter(|v| !v.is_null());
    let mut bits = Map::new();
    for k in ["limitations", "db_versions", "withheld", "not_assessed"] {
        if let Some(v) = data.shift_remove(k) {
            bits.insert(k.into(), v);
        }
    }
    // lane D answers a withheld site with withheld="withheld_sensitive" | "withheld_minor": keep the
    // word in data and count it in the envelope's withheld block
    if let Some(Value::String(why)) = bits.get("withheld").cloned() {
        let counted = if why == "withheld_minor" {
            json!({"minor_rule": 1})
        } else {
            json!({"sensitive": 1})
        };
        data.insert("withheld".into(), Value::String(why));
        bits.insert("withheld".into(), counted);
    }
    data.insert(
        "quota".into(),
        json!({"used_today": call.usage.lookups + 1, "daily_cap": cap}),
    );
    let mut limitations: Vec<Value> = bits
        .get("limitations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let untested = data.get("calls").and_then(Value::as_array).is_some_and(|calls| {
        calls.iter().any(|c| {
            matches!(
                c.get("call_state").and_then(Value::as_str),
                Some("not_on_array" | "not_covered")
            )
        })
    });
    if untested {
        limitations.push(json!(
            "Not tested by this source at this position. Unknown, not negative."
        ));
    }
    let mut a = Answer::new(data);
    a.budget = if region.is_some() { 2000 } else { 800 };
    a.limitations = limitations;
    a.db_versions = bits
        .get("db_versions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    a.withheld = bits.get("withheld").cloned().filter(|v| v.is_object());
    a.not_assessed = bits
        .get("not_assessed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    a.counters.lookups = 1;
    a.inner_next_cursor = inner_next;
    Ok(a)
}
