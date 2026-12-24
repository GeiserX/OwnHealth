//! Which drug of the drug table a medicine record is. This is the only rule for it: the drug check, the
//! status rules, the dashboard, the gene grid, the calculators and the records API all ask here, so a
//! medicine reads as the same drug everywhere.
//!
//! The saved RxNorm code comes first when the bundled CPIC snapshot knows it, then the ingredient, then
//! the name. A code of another system, or one the snapshot does not hold (a product code), says nothing
//! here and the words decide. When the code and the words name different drugs, the code decides and the
//! difference is returned with it, so a caller can show it.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::engine::{drug_key, str_of};
use crate::pack::{Pack, cpic_snapshot};

/// The spellings of the RxNorm code system in use, compared without case: our imports' short name, the
/// FHIR URL, and the OID as FHIR and as C-CDA write it.
const RXNORM: [&str; 4] = [
    "rxnorm",
    "http://www.nlm.nih.gov/research/umls/rxnorm",
    "urn:oid:2.16.840.1.113883.6.88",
    "2.16.840.1.113883.6.88",
];

/// The code names one drug and the ingredient or the name another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DrugConflict {
    pub code_drug: String,
    pub text_drug: String,
}

/// The drug a medicine record is, by its CPIC name: the key of `drugs.yaml`, `drug_labs.yaml`, the
/// inhibitor table and the snapshot's `drugname`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DrugIdentity {
    pub drug: String,
    pub conflict: Option<DrugConflict>,
}

/// RxNorm code to CPIC drug name, read from the snapshot once.
fn coded_drugs() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        // a snapshot that does not parse fails every drug check by its own error
        let Ok(snap) = cpic_snapshot() else {
            return HashMap::new();
        };
        ["drugs", "drugs_ids_only"]
            .into_iter()
            .filter_map(|part| snap.get(part)?.as_array())
            .flatten()
            .filter_map(|d| {
                let code = d.get("drugid")?.as_str()?.strip_prefix("RxNorm:")?;
                Some((code.to_string(), d.get("name")?.as_str()?.to_string()))
            })
            .collect()
    })
}

/// The drug a record's own RxNorm code names, when the snapshot holds the code.
pub(crate) fn coded_drug(med: &Map<String, Value>) -> Option<&'static str> {
    let system = str_of(med, "code_system")?.trim();
    if !RXNORM.iter().any(|s| s.eq_ignore_ascii_case(system)) {
        return None;
    }
    coded_drugs().get(str_of(med, "code")?.trim()).map(String::as_str)
}

/// The drug a medicine record is, or None when neither its code nor its words are in the drug table.
/// Reads only `code_system`, `code`, `ingredient` and `name` of the record.
pub fn drug_identity(pack: &Pack, med: &Map<String, Value>) -> Option<DrugIdentity> {
    let by_text = |field: &str| drug_key(pack, str_of(med, field));
    let Some(code_drug) = coded_drug(med) else {
        let drug = by_text("ingredient").or_else(|| by_text("name"))?;
        return Some(DrugIdentity { drug, conflict: None });
    };
    let conflict = ["ingredient", "name"]
        .into_iter()
        .filter_map(by_text)
        .find(|text_drug| text_drug.as_str() != code_drug)
        .map(|text_drug| DrugConflict {
            code_drug: code_drug.to_string(),
            text_drug,
        });
    Some(DrugIdentity {
        drug: code_drug.to_string(),
        conflict,
    })
}

/// Every drug a medicine record may be: the drug it is first, then the drug of its words when they differ
/// from the code. A warning that is raised for a drug asks here, so a record in conflict never loses the
/// warnings of either drug.
pub fn med_drugs(pack: &Pack, med: &Map<String, Value>) -> Vec<String> {
    drug_identity(pack, med)
        .into_iter()
        .flat_map(|id| [Some(id.drug), id.conflict.map(|c| c.text_drug)])
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::load_pack;
    use ownhealth_core::Result;
    use serde_json::json;

    fn identity(med: Value) -> Result<Option<DrugIdentity>> {
        let pack = load_pack()?;
        Ok(drug_identity(&pack, med.as_object().unwrap_or(&Map::new())))
    }

    fn plain(drug: &str) -> Option<DrugIdentity> {
        Some(DrugIdentity {
            drug: drug.into(),
            conflict: None,
        })
    }

    /// The name a code gives is used as a key of the pack, so every drug of the snapshot needs one.
    #[test]
    fn every_coded_drug_is_a_key_of_the_pack() -> Result<()> {
        let pack = load_pack()?;
        assert!(coded_drugs().len() >= 49, "{}", coded_drugs().len());
        for (code, name) in coded_drugs() {
            assert!(
                pack.drugs.contains_key(name),
                "RxNorm {code}: {name} needs a drugs.yaml entry"
            );
        }
        Ok(())
    }

    #[test]
    fn a_known_code_decides_in_every_spelling_of_its_system() -> Result<()> {
        for system in RXNORM.into_iter().chain(["RxNorm", "RXNORM", " rxnorm "]) {
            let med = json!({"name": "Zorvexil", "code_system": system, "code": "32968"});
            assert_eq!(identity(med)?, plain("clopidogrel"), "{system}");
        }
        Ok(())
    }

    #[test]
    fn an_unknown_code_or_another_system_leaves_the_words_to_decide() -> Result<()> {
        for (system, code) in [
            (json!("rxnorm"), json!("999999999")),
            (json!("rxnorm"), Value::Null),
            (json!("http://www.whocc.no/atc"), json!("32968")),
            (json!("http://snomed.info/sct"), json!("32968")),
            (Value::Null, json!("32968")),
        ] {
            let med = |name: &str| json!({"name": name, "code_system": system, "code": code});
            assert_eq!(identity(med("Zocor 20 mg"))?, plain("simvastatin"), "{system} {code}");
            assert_eq!(identity(med("Zorvexil"))?, None, "{system} {code}");
        }
        // the ingredient comes before the name, and the two disagreeing is not a code conflict
        assert_eq!(
            identity(json!({"name": "Zocor", "ingredient": "warfarina"}))?,
            plain("warfarin")
        );
        Ok(())
    }

    #[test]
    fn the_code_decides_and_words_that_name_another_drug_are_reported() -> Result<()> {
        let conflict = Some(DrugIdentity {
            drug: "simvastatin".into(),
            conflict: Some(DrugConflict {
                code_drug: "simvastatin".into(),
                text_drug: "warfarin".into(),
            }),
        });
        for words in [
            json!({"name": "Aldocumar"}),
            json!({"name": "Zorvexil", "ingredient": "warfarin"}),
            // one of the two agrees with the code, the other does not
            json!({"name": "Zocor", "ingredient": "warfarin"}),
            json!({"name": "Aldocumar 5 mg", "ingredient": "simvastatina"}),
        ] {
            let mut med = words.clone();
            med["code_system"] = json!("rxnorm");
            med["code"] = json!("36567");
            assert_eq!(identity(med)?, conflict, "{words}");
        }
        let pack = load_pack()?;
        let both = json!({"name": "Aldocumar", "code_system": "rxnorm", "code": "36567"});
        assert_eq!(
            med_drugs(&pack, both.as_object().unwrap_or(&Map::new())),
            ["simvastatin", "warfarin"]
        );
        let agrees = json!({"name": "Zocor", "ingredient": "simvastatina", "code_system": "rxnorm", "code": "36567"});
        assert_eq!(
            med_drugs(&pack, agrees.as_object().unwrap_or(&Map::new())),
            ["simvastatin"]
        );
        assert_eq!(identity(agrees)?, plain("simvastatin"));
        Ok(())
    }

    #[test]
    fn the_json_shape_is_the_one_the_records_api_documents() -> Result<()> {
        let id = identity(json!({"name": "Aldocumar", "code_system": "rxnorm", "code": "36567"}))?;
        assert_eq!(
            json!(id),
            json!({"drug": "simvastatin", "conflict": {"code_drug": "simvastatin", "text_drug": "warfarin"}})
        );
        let id = identity(json!({"name": "Zocor"}))?;
        assert_eq!(json!(id), json!({"drug": "simvastatin", "conflict": null}));
        Ok(())
    }
}
