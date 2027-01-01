//! check_drug (`mcp/tools/drug.py`, mcp.md 5.6): PGx, phenoconversion by current medications, and
//! the labs a prescriber looks at, joined for one drug. Lane E builds the answer; here each part
//! stays behind its scope, whatever the backing service returns, and the missing parts are named
//! in `withheld.by_scope`.

use std::collections::{BTreeSet, HashSet};

use serde_json::{Map, Value, json};

use ownhealth_core::Error;
use ownhealth_core::access::today_utc;
use ownhealth_rules::DrugDay;

use super::{Answer, Call, Fail, ToolError, ToolResult, ToolSpec};
use crate::envelope::wrap_plain;
use crate::gate;

const NOTICE: &str = "Information from your records, not medical advice. Discuss with your prescriber.";
/// data key -> scopes it needs, all of them.
const PART_SCOPES: [(&str, &[&str]); 5] = [
    ("pgx", &["read:genome"]),
    // each entry applies to the profile's phenotype, so it is genome data
    ("guidance", &["read:genome"]),
    ("phenoconversion", &["read:genome", "read:records"]),
    ("current_medications_relevant", &["read:records"]),
    ("relevant_labs", &["read:labs"]),
];
const ENVELOPE_FIELDS: [&str; 6] = [
    "limitations",
    "not_assessed",
    "db_versions",
    "withheld",
    "evidence",
    "notice",
];

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile": {"type": "string"},
            "drug": {
                "type": "string",
                "minLength": 1,
                "maxLength": 100,
                "description": "Generic or brand name in es/en, or a CPIC drug id",
            },
            "as_of": {"type": "string"},
            "cursor": {"type": "string", "description": "next_cursor of the previous answer: more relevant_labs"},
        },
        "required": ["drug"],
        "additionalProperties": false,
    })
}

pub static SPEC: ToolSpec = ToolSpec {
    name: "check_drug",
    title: "Check a drug against the record",
    description: "Everything the record says about one drug for one profile, in one call: pharmacogenomic guidance \
(CPIC, DPWG) for the profile's genotypes, current medications that change a gene's function \
(phenoconversion), current medications that matter for the drug, and the labs a prescriber would look \
at. Guidance is quoted with its source; it is followed by 'Discuss with your prescriber.' Parts this \
token cannot read are named in withheld.by_scope. Drug-drug interactions beyond phenoconversion are \
not assessed.",
    input_schema: schema,
    any_scope: &["read:genome", "read:records", "read:labs"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn list_of(extra: &Map<String, Value>, key: &str) -> Vec<Value> {
    match extra.get(key) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

pub async fn check_drug(call: &mut Call<'_>) -> ToolResult<Answer> {
    let perm = call.perm()?.clone();
    let scopes = perm.read_scopes_for_sensitive("read:records");
    let pid = call.profile_id()?;
    let drug = call.arg_str("drug").unwrap_or_default().to_string();
    let day = call.as_of.day;
    // Only a caller who names a past day gets one: without `as_of`, the day is the one of the first page.
    let named = call.arg_str("as_of").is_some_and(|v| !v.is_empty());
    let seen: Option<HashSet<String>> = if named && day < today_utc() {
        // A past day also reads earlier versions, and an earlier version can cite a source that has been closed or has
        // left since then. So every source is asked first, by the gate that the finished answer applies.
        let mut sources = ownhealth_rules::drugs::past_sources(&mut *call.conn, pid, &drug, &scopes, day).await?;
        let (policy, at) = (call.gate()?, call.withdrawn_at());
        let v2 = super::v2_call(Some(&SPEC), &call.args);
        let hidden = gate::hidden_reasons_for(&mut *call.conn, &perm, policy, &sources, v2, at).await?;
        sources.retain(|src| !hidden.contains_key(src));
        Some(sources.into_iter().collect())
    } else {
        None
    };
    let on = seen
        .as_ref()
        .map_or(DrugDay::Now(day), |sources| DrugDay::Past(day, sources));
    let raw = call
        .svc
        .check_drug(&mut *call.conn, pid, &drug, &scopes, &call.lang, on)
        .await
        .map_err(|e| match e {
            // a name outside the drug table never resolves on a retry, so say what to change
            Error::NotFound(_) => match ownhealth_rules::unknown_drug_help(&drug) {
                Ok((drug_count, suggestions)) => {
                    let versions = ownhealth_rules::drug_db_versions().unwrap_or(Value::Null);
                    let near = if suggestions.is_empty() {
                        String::new()
                    } else {
                        format!("Close names it knows: {}. ", suggestions.join(", "))
                    };
                    ToolError::fix(
                        "drug_unknown",
                        format!(
                            "'{drug}' is not in the drug table, which knows {drug_count} drugs: those with CPIC \
                             gene-drug guidance and others a check can name, such as the FDA's CYP inhibitors. A drug \
                             outside it gets no gene-drug check here."
                        ),
                        format!(
                            "{near}Use the generic name (for example atorvastatin) or its RxNorm id (RxNorm:83367)."
                        ),
                    )
                    .with("drug_count", json!(drug_count))
                    .with("suggestions", json!(suggestions))
                    // which CPIC data the name was not found in, as the REST answer says
                    .with("db_versions", versions)
                    .into()
                }
                Err(other) => Fail::from(other),
            },
            other => Fail::from(other),
        })?;
    let mut raw = match raw {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let mut extra = Map::new();
    for k in ENVELOPE_FIELDS {
        if let Some(v) = raw.shift_remove(k) {
            extra.insert(k.into(), v);
        }
    }
    wrap_plain(raw.get_mut("current_medications_relevant"), "name", "fhir_note");
    wrap_plain(raw.get_mut("phenoconversion"), "by", "fhir_note");
    // lane E's sentence quotes the medication name, which is free text from imports or people
    wrap_plain(raw.get_mut("phenoconversion"), "text", "fhir_note");
    let mut by_scope: BTreeSet<String> = extra
        .get("withheld")
        .and_then(|w| w.get("by_scope"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    for (key, need) in PART_SCOPES {
        let missing: Vec<&str> = need.iter().copied().filter(|s| !scopes.contains(*s)).collect();
        if !missing.is_empty() {
            raw.shift_remove(key);
            by_scope.extend(missing.iter().map(|s| crate::gate::scope_label(s)));
        }
    }
    // whether the profile takes the drug comes from the medication records; lane E answers null
    // without read:records, and so does this layer whatever the service returns
    if !scopes.contains("read:records")
        && let Some(Value::Object(d)) = raw.get_mut("drug")
        && let Some(t) = d.get_mut("currently_taking")
    {
        *t = Value::Null;
    }
    let mut withheld = match extra.get("withheld") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    withheld.insert("by_scope".into(), json!(by_scope));
    // the rules engine always names the drug-drug interaction gap, in the reader's language
    let not_assessed = list_of(&extra, "not_assessed");
    let pageable = matches!(raw.get("relevant_labs"), Some(Value::Array(_))).then_some("relevant_labs");
    let mut a = Answer::new(raw);
    a.pageable = pageable;
    a.budget = 4000;
    a.limitations = list_of(&extra, "limitations");
    a.limitations.extend(call.day_precision_limitation());
    a.not_assessed = not_assessed;
    a.db_versions = match extra.get("db_versions") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    a.withheld = Some(Value::Object(withheld));
    a.evidence = list_of(&extra, "evidence");
    a.notice = Some(NOTICE.into());
    Ok(a)
}
