//! Which argument error a tool reports, and its words, match 0.1.1's `jsonschema.validate`
//! (`best_match`, Python `repr`). The messages below are python-jsonschema 4.26's output for the
//! Python tool schemas.

mod common;

use common::*;
use serde_json::json;

#[tokio::test]
async fn argument_errors_read_as_python_jsonschema_wrote_them() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let cases = [
        (
            "get_trend",
            json!({"profile": "alex", "analyte": "ldl_c"}),
            "Invalid arguments: 'code' is a required property",
        ),
        (
            "search_observations",
            json!({"profile": "alex"}),
            "Invalid arguments: {'profile': 'alex'} is not valid under any of the given schemas",
        ),
        (
            "search_observations",
            json!({"profile": "alex", "query": "ldl", "units": "si", "limit": 5}),
            "Invalid arguments: Additional properties are not allowed ('limit', 'units' were unexpected)",
        ),
        (
            "search_observations",
            json!({"profile": "alex", "category": "vital-signs"}),
            "Invalid arguments: {'profile': 'alex', 'category': 'vital-signs'} is not valid under any of the given schemas",
        ),
        (
            "search_observations",
            json!({"profile": "alex", "query": "ldl", "category": "vital-signs"}),
            "Invalid category: 'vital-signs' is not one of ['lab', 'vital', 'wearable', 'any']",
        ),
        (
            "check_drug",
            json!({"profile": "alex", "drug": ""}),
            "Invalid drug: '' should be non-empty",
        ),
        (
            "lookup_variant",
            json!({"profile": "alex", "rsid": "rs1", "hgvs": "x"}),
            "Invalid arguments: {'profile': 'alex', 'rsid': 'rs1', 'hgvs': 'x'} is valid under each of {'required': ['hgvs']}, {'required': ['rsid']}",
        ),
        (
            "lookup_variant",
            json!({"profile": "alex", "region": "chr1:1"}),
            "Invalid region: 'chr1:1' does not match '^chr[0-9XYM]+:\\\\d+-\\\\d+$'",
        ),
        (
            "get_trend",
            json!({"profile": "alex", "code": "ldl", "window": "P3W", "resolution": "hour"}),
            "Invalid window: 'P3W' does not match '^(P\\\\d+[DMY]|all)$'",
        ),
        (
            "get_trend",
            json!({"profile": 3, "code": 4.5}),
            "Invalid profile: 3 is not of type 'string'",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, args, want) in cases {
        let e = c.call_tool(name, args.clone()).await?.err();
        assert_eq!(e["code"], "bad_input", "{name} {args}");
        if e["message"] != json!(want) {
            wrong.push(format!("{name} {args}\n  want {want}\n  got  {}", e["message"]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Conditional schemas use the JSON Schema validator. Simple schemas keep the legacy wording.
#[test]
fn every_tool_schema_is_walked() -> R {
    use ownhealth_mcp::tools::{REGISTRY, pyschema};
    let invalid = json!({"profile": 1, "unexpected": [1.5, null]});
    for spec in REGISTRY {
        let schema = (spec.input_schema)();
        if schema.get("allOf").is_some() || schema.get("if").is_some() {
            assert!(!jsonschema::validator_for(&schema)?.is_valid(&invalid), "{}", spec.name);
        } else {
            let walked = pyschema::iter_errors(&invalid, &schema);
            assert!(walked.is_some_and(|e| !e.is_empty()), "{}", spec.name);
        }
    }
    Ok(())
}

/// Conditional limits in the import schema use the v2 JSON Schema validator.
#[test]
fn begin_import_schema_enforces_the_fhir_limit() -> R {
    let schema = (ownhealth_mcp::tools::imports::BEGIN.input_schema)();
    let validator = jsonschema::validator_for(&schema)?;
    let maximum = ownhealth_core::documents::import_transfer::FHIR_BYTES_MAX;
    let mut arguments = json!({
        "profile": "alex",
        "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f771",
        "purpose": "document",
        "format": "fhir_json",
        "filename": "synthetic.json",
        "bytes": maximum,
        "sha256": "0".repeat(64)
    });
    assert!(validator.is_valid(&arguments));
    arguments["bytes"] = json!(maximum + 1);
    assert!(!validator.is_valid(&arguments));
    arguments["format"] = json!("fhir_ndjson");
    assert!(!validator.is_valid(&arguments));
    arguments["format"] = json!("pdf");
    assert!(validator.is_valid(&arguments));
    Ok(())
}

/// A daily wearables CSV is capped at the size the import accepts, not the document cap.
#[test]
fn begin_import_schema_enforces_the_daily_csv_limit() -> R {
    let schema = (ownhealth_mcp::tools::imports::BEGIN.input_schema)();
    let validator = jsonschema::validator_for(&schema)?;
    let maximum = ownhealth_core::derived_wearables::MAX_BYTES;
    let mut arguments = json!({
        "profile": "alex",
        "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f771",
        "purpose": ownhealth_core::derived_wearables::KIND,
        "format": ownhealth_core::derived_wearables::FORMAT,
        "filename": "synthetic.csv",
        "bytes": maximum,
        "sha256": "0".repeat(64)
    });
    assert!(validator.is_valid(&arguments));
    arguments["bytes"] = json!(maximum + 1);
    assert!(!validator.is_valid(&arguments));
    Ok(())
}
