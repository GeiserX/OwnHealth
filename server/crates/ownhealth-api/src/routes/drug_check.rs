//! Lane E: `api/drug_check.py`. Check one drug for one profile, the same data block as the MCP
//! `check_drug` tool.
//!
//! ```text
//! GET /api/profiles/{p}/drug-check?drug=&lang=   read:genome, read:records or read:labs
//! GET /api/drugs/lookup?name=                      any signed-in caller
//! ```
//!
//! The audit row holds the drug's id and a hash of what was typed, never the typed name.

use std::collections::{BTreeSet, HashMap};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use ownhealth_core::access::Principal;
use ownhealth_core::audit::{hash_arg, write_audit};
use ownhealth_core::{Error, Runtime};
use serde_json::{Value, json};

use super::auth::{Check, Fail, R, detail, ok};
use super::status::event;
use crate::error::ApiError;
use crate::extract::Caller;

const SCOPES: [&str; 3] = ["read:genome", "read:records", "read:labs"];

pub async fn drug_check(rt: &Runtime, principal: &Principal, p: &str, drug: &str, lang: Option<&str>) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone()).require(&mut tx, p, None, None).await?;
    if !SCOPES.iter().any(|s| perm.has(s)) {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This needs read:genome, read:records or read:labs.",
        ));
    }
    let lang = lang.filter(|l| !l.is_empty()).unwrap_or(&principal.lang);
    let scopes = perm.read_scopes_for_sensitive("read:records");
    let out = match ownhealth_rules::check_drug(&mut tx, perm.profile.id, drug, &scopes, lang, None).await {
        Err(Error::NotFound(_)) => {
            // say what the table covers and the nearest names it knows, so the page can offer them
            let (drug_count, suggestions) = ownhealth_rules::unknown_drug_help(drug)?;
            return Err(Fail::Api(
                ApiError::new(
                    StatusCode::NOT_FOUND,
                    "drug_unknown",
                    "This drug name is not in the drug table.",
                )
                .with("drug_count", json!(drug_count))
                .with("suggestions", json!(suggestions))
                .with("db_versions", ownhealth_rules::drug_db_versions()?),
            ));
        }
        other => other?,
    };
    let rows = |part: &str| out[part].as_array().into_iter().flatten();
    // a quoted text can come from another source than the result it speaks of
    let quoted = rows("guidance").flat_map(|g| g["based_on"].as_array().into_iter().flatten());
    let srcs: BTreeSet<String> = ["pgx", "current_medications_relevant", "relevant_labs"]
        .into_iter()
        .flat_map(rows)
        .map(|x| &x["src"])
        .chain(quoted)
        .filter_map(|s| s.as_str().filter(|s| !s.is_empty()).map(str::to_string))
        .collect();
    let id = [&out["drug"]["cpic_drug_id"], &out["drug"]["name"]]
        .into_iter()
        .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let mut e = event(principal, perm.profile.id, "GET /api/profiles/{p}/drug-check");
    e.resource_type = Some("drug_check".into());
    e.resource_ids = Some(vec![id.to_string()]);
    e.src_ids = Some(srcs.into_iter().collect());
    e.args_summary = Some(hash_arg(drug));
    e.withheld = Some(json!({"by_scope": out["withheld"]["by_scope"]}));
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(out)
}

/// `drug: str = Query(..., min_length=1, max_length=80)`: a missing or bad drug answers 422, as a
/// `lang` outside the registry does.
fn params(q: &HashMap<String, String>) -> R<(String, Option<&'static str>)> {
    let mut check = Check::query();
    let drug = q.get("drug");
    if drug.is_none() {
        check.push("missing", "drug", "Field required", Value::Null);
    }
    check.len("drug", drug.map(String::as_str), 1, 80);
    let lang = check.query_lang(q.get("lang").map(String::as_str));
    check.done()?;
    Ok((drug.cloned().unwrap_or_default(), lang))
}

async fn get_drug_check(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> R {
    let (drug, lang) = params(&q)?;
    ok(drug_check(&rt, &c, &p, &drug, lang).await?)
}

/// The RxNorm system a drug-table id `RxNorm:<code>` names.
const RXNORM: &str = "http://www.nlm.nih.gov/research/umls/rxnorm";

/// `GET /drugs/lookup?name=`: the coded match the drug table has for a medicine name typed by hand,
/// so the form can offer it before saving: `{name, code_system, code}`. A name the table does not
/// know, or knows with no RxNorm id, answers 404 `drug_unknown`. It reads no one's data, so it
/// writes no audit row; the caller must still be signed in.
async fn lookup_drug(Caller(_c): Caller, Query(q): Query<HashMap<String, String>>) -> R {
    let mut check = Check::query();
    let name = q.get("name");
    if name.is_none() {
        check.push("missing", "name", "Field required", Value::Null);
    }
    check.len("name", name.map(String::as_str), 1, 80);
    check.done()?;
    let name = name.cloned().unwrap_or_default();
    let found = ownhealth_rules::lookup_drug(&name)?;
    let coded = found.as_ref().and_then(|d| {
        let id = d["cpic_drug_id"].as_str()?;
        let code = id.strip_prefix("RxNorm:")?;
        Some(json!({"name": d["name"], "code_system": RXNORM, "code": code}))
    });
    match coded {
        Some(v) => ok(v),
        None => Err(Fail::Api(ApiError::new(
            StatusCode::NOT_FOUND,
            "drug_unknown",
            "This drug name is not in the drug table.",
        ))),
    }
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/drug-check", get(get_drug_check))
        .route("/drugs/lookup", get(lookup_drug))
}
