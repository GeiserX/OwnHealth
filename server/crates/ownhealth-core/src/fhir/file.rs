//! Read the top-level resources in a FHIR JSON or NDJSON file. Staging and ingestion share
//! this parser. The importer expands Bundles and decides which records can be filed.

use std::io::{self, BufRead};

use serde_json::Value;

use crate::{Error, Result};

/// Pass each resource to `visit` with its one-based line number for NDJSON.
pub fn read(mut reader: impl BufRead, ndjson: bool, mut visit: impl FnMut(Option<usize>, Value)) -> Result<()> {
    if !ndjson {
        let resource = serde_json::from_reader(reader).map_err(parse_error)?;
        check_resource(&resource, None)?;
        visit(None, resource);
        return Ok(());
    }

    let mut buffer = Vec::new();
    let mut number = 0;
    let mut found = false;
    while reader.read_until(b'\n', &mut buffer)? != 0 {
        // Match the importer's line numbering for LF, CRLF and CR.
        let line = buffer.strip_suffix(b"\n").unwrap_or(&buffer);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        for line in line.split(|&byte| byte == b'\r') {
            number += 1;
            if line.trim_ascii().is_empty() {
                continue;
            }
            let resource = serde_json::from_slice(line).map_err(parse_error)?;
            check_resource(&resource, Some(number))?;
            visit(Some(number), resource);
            found = true;
        }
        buffer.clear();
    }
    if !found {
        return Err(not_resource(None));
    }
    Ok(())
}

fn parse_error(error: serde_json::Error) -> Error {
    if error.is_io() {
        return io::Error::from(error).into();
    }
    Error::Invalid(error.to_string())
}

fn check_resource(resource: &Value, number: Option<usize>) -> Result<()> {
    let fhir_type = resource
        .get("resourceType")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphabetic()));
    let genome_facts = resource
        .get("schema")
        .and_then(Value::as_str)
        .is_some_and(|schema| schema.starts_with("ownhealth.genome-facts/"));
    if fhir_type && !genome_facts {
        return Ok(());
    }
    Err(not_resource(number))
}

fn not_resource(number: Option<usize>) -> Error {
    let at = number.map_or_else(|| "/".to_string(), |number| format!("L{number}"));
    Error::Invalid(format!("not a FHIR resource at {at}"))
}
