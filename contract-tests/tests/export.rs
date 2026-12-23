//! The full export (api/export.py, export/__init__.py): a zip of FHIR R4 NDJSON, the original files,
//! the genome files and the raw tables, with a manifest that hashes every entry; step-up and
//! management required. Python: tests/security/test_export_delete.py.

use std::collections::BTreeSet;
use std::io::Read;

use anyhow::Context;
use ownhealth_contract_tests::shape::assert_shape;
use ownhealth_contract_tests::{Client, uniq};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn unzip(bytes: &[u8]) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec()))?;
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        out.push((f.name()?.to_string(), buf));
    }
    Ok(out)
}

/// Entry names with the sha256 and uuid path parts replaced, so two databases compare.
fn layout(entries: &[(String, Vec<u8>)]) -> anyhow::Result<BTreeSet<String>> {
    let sha = regex::Regex::new(r"^files/[0-9a-f]{64}/")?;
    let uuid = regex::Regex::new(r"^genome/[0-9a-f-]{36}/")?;
    Ok(entries
        .iter()
        .map(|(n, _)| {
            uuid.replace(&sha.replace(n, "files/<sha256>/"), "genome/<dataset>/")
                .to_string()
        })
        .collect())
}

fn ndjson(entries: &[(String, Vec<u8>)], name: &str) -> anyhow::Result<Vec<Value>> {
    let (_, b) = entries
        .iter()
        .find(|(n, _)| n == name)
        .with_context(|| format!("no {name}"))?;
    String::from_utf8_lossy(b)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| Ok(serde_json::from_str(l)?))
        .collect()
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn the_demo_export_of_alex() -> anyhow::Result<()> {
    let c = Client::new()?;
    let r = c
        .post("/api/profiles/alex/export", &json!({}))
        .await?
        .expect(200)?;
    assert_eq!(r.header("content-type").as_deref(), Some("application/zip"));
    assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
    let cd = r
        .header("content-disposition")
        .context("content-disposition")?;
    let re =
        regex::Regex::new(r#"^attachment; filename="ownhealth-alex-\d{4}-\d{2}-\d{2}\.zip"$"#)?;
    assert!(re.is_match(&cd), "{cd}");
    let entries = unzip(&r.body)?;
    let names = layout(&entries)?;
    for want in [
        "export-manifest.json",
        "fhir/Patient.ndjson",
        "fhir/Observation.ndjson",
        "fhir/Condition.ndjson",
        "fhir/MedicationStatement.ndjson",
        "fhir/Immunization.ndjson",
        "fhir/DocumentReference.ndjson",
        "fhir/Provenance.ndjson",
        "ownhealth/audit_event.ndjson",
        "ownhealth/document.ndjson",
        "ownhealth/genome_finding.ndjson",
        "ownhealth/note.ndjson",
        "ownhealth/note_quote.ndjson",
        "ownhealth/note_source.ndjson",
        "ownhealth/review_item.ndjson",
        "ownhealth/src.ndjson",
        "ownhealth/wearable_sample.ndjson",
        "ownhealth/wearable_rollup.ndjson",
    ] {
        assert!(names.contains(want), "{want} missing from {names:?}");
    }
    assert!(
        names.contains("files/<sha256>/LabNorte_2026-09-14.pdf"),
        "{names:?}"
    );
    // the manifest hashes every other entry
    let (_, mb) = entries
        .iter()
        .find(|(n, _)| n == "export-manifest.json")
        .context("manifest")?;
    let manifest: Value = serde_json::from_slice(mb)?;
    assert_shape("export_manifest_alex", &manifest)?;
    assert_eq!(manifest["format"], "ownhealth.export/v1");
    assert_eq!(manifest["fhir_version"], "4.0.1");
    assert_eq!(manifest["profile"]["slug"], "alex");
    assert_eq!(manifest["missing_blobs"], json!([]));
    // the switch that shows sensitive genome data is off in the demo, for the owner too
    assert!(!names.iter().any(|n| n.starts_with("genome/")), "{names:?}");
    assert!(
        manifest["left_out"][0]
            .as_str()
            .is_some_and(|line| line.contains("switch"))
    );
    let files = manifest["files"].as_array().context("files")?;
    assert_eq!(files.len(), entries.len() - 1);
    for f in files {
        let path = f["path"].as_str().context("path")?;
        let (_, b) = entries
            .iter()
            .find(|(n, _)| n == path)
            .with_context(|| format!("{path} listed but absent"))?;
        assert_eq!(
            f["sha256"],
            json!(
                Sha256::digest(b)
                    .iter()
                    .map(|x| format!("{x:02x}"))
                    .collect::<String>()
            ),
            "{path}"
        );
        assert_eq!(f["bytes"], json!(b.len()), "{path}");
    }
    let patient = ndjson(&entries, "fhir/Patient.ndjson")?;
    assert_eq!(patient.len(), 1);
    // each line of a raw table is its whole row (a column named `t` once made it a bare timestamp)
    for (name, _) in entries.iter().filter(|(n, _)| n.starts_with("ownhealth/")) {
        for line in ndjson(&entries, name)? {
            assert!(line.is_object(), "{name}: a line is not a row: {line}");
        }
    }
    let raw = |name: &str| -> anyhow::Result<Value> {
        let lines = ndjson(&entries, &format!("ownhealth/{name}.ndjson"))?;
        assert!(!lines.is_empty(), "the demo has {name} rows");
        Ok(Value::Array(lines))
    };
    assert_shape(
        "export_raw_wearables_alex",
        &json!({
            "wearable_source": raw("wearable_source")?,
            "wearable_sample": raw("wearable_sample")?,
            "wearable_rollup": raw("wearable_rollup")?,
        }),
    )?;
    assert_eq!(patient[0]["resourceType"], "Patient");
    let counts = &manifest["counts"];
    assert_eq!(
        counts["Observation"],
        json!(ndjson(&entries, "fhir/Observation.ndjson")?.len())
    );
    // audited, with the counts and the size
    let audit = c.audit(500).await?;
    let e = audit
        .iter()
        .find(|e| e["action"] == "export" && e["profile"] == "alex")
        .context("export audit row")?;
    assert_eq!(
        (e["via"].clone(), e["tool"].clone(), e["profile"].clone()),
        (
            json!("export"),
            json!("POST /api/profiles/export"),
            json!("alex")
        )
    );
    assert_eq!(e["bytes_out"], json!(r.body.len()));
    assert_eq!(
        e["args_summary"],
        json!(format!("fmt=zip;files={}", files.len()))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn a_small_export_holds_exactly_what_was_written() -> anyhow::Result<()> {
    let c = Client::new()?;
    let p = c.new_relative().await?;
    c.post(
        &format!("/api/profiles/{p}/records/condition"),
        &json!({"text": "Asthma", "onset": "2001-05-01"}),
    )
    .await?
    .expect(201)?;
    c.post(
        &format!("/api/profiles/{p}/manual-observations"),
        &json!({"name": "Peso", "value": "70.5", "unit": "kg", "effective_at": "2026-10-01T08:00:00Z", "category": "vital-signs"}),
    )
    .await?
    .expect(201)?;
    let r = c
        .post(&format!("/api/profiles/{p}/export"), &json!({"fmt": "zip"}))
        .await?
        .expect(200)?;
    let entries = unzip(&r.body)?;
    let cond = ndjson(&entries, "fhir/Condition.ndjson")?;
    assert_eq!(cond.len(), 1);
    assert_eq!(cond[0]["code"]["text"], "Asthma", "{}", cond[0]);
    let obs = ndjson(&entries, "fhir/Observation.ndjson")?;
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0]["resourceType"], "Observation");
    let prov = ndjson(&entries, "fhir/Provenance.ndjson")?;
    assert_eq!(prov.len(), 2, "one Provenance per src id");
    let patient = ndjson(&entries, "fhir/Patient.ndjson")?;
    assert_eq!(patient[0]["birthDate"], "1980-04-02");
    assert_shape("export_small_patient", &patient[0])?;
    assert_shape("export_small_condition", &cond[0])?;
    assert_shape("export_small_observation", &obs[0])?;
    let r = c
        .post(&format!("/api/profiles/{p}/export"), &json!({"fmt": "tar"}))
        .await?;
    assert_eq!(r.status, 422);
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn export_needs_management_and_a_fresh_login() -> anyhow::Result<()> {
    let c = Client::new()?;
    let r = c.post("/api/profiles/sam/export", &json!({})).await?;
    assert_eq!(
        (r.status, r.code()),
        (403, Some("forbidden")),
        "a viewer cannot export"
    );
    let slug = c.new_relative().await?;
    let m = c.enrolled_member(&format!("Exporter {}", uniq())).await?;
    let code = m.recovery_codes[0].as_str().context("code")?;
    let r = c
        .post("/api/auth/recovery", &json!({"code": code}))
        .await?
        .expect(200)?;
    let stale = c.with_session(&r.cookie_value("oh_session").context("cookie")?);
    let r = stale
        .post(&format!("/api/profiles/{slug}/export"), &json!({}))
        .await?;
    assert_eq!((r.status, r.code()), (403, Some("step_up_required")));
    // the export is a REST action only: no MCP tool exports
    let (_, plain) = c
        .token(json!({"scopes": ownhealth_contract_tests::ALL_SCOPES}))
        .await?;
    let names = ownhealth_contract_tests::Mcp::new(&plain)?
        .tool_names()
        .await?;
    assert!(!names.iter().any(|n| n.contains("export")));
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn daily_wearable_export_keeps_rows_method_and_original() -> anyhow::Result<()> {
    let c = Client::new()?;
    let profile = c.new_relative().await?;
    let root = format!("/api/profiles/{profile}");
    let csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\r\n",
        "2026-03-29,steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,false\r\n",
    );
    let mut body = json!({"filename": "synthetic-steps.csv", "csv": csv});
    let preview = c
        .post(&format!("{root}/wearables/derived/preview"), &body)
        .await?
        .expect(200)?;
    body["checksum"] = preview.json["checksum"].clone();
    let saved = c
        .post(&format!("{root}/wearables/derived/import"), &body)
        .await?
        .expect(200)?;
    let r = c
        .post(&format!("{root}/export"), &json!({}))
        .await?
        .expect(200)?;
    let entries = unzip(&r.body)?;
    assert!(
        entries
            .iter()
            .any(|(path, content)| path.ends_with("/synthetic-steps.csv")
                && content == csv.as_bytes())
    );
    let methods = ndjson(&entries, "ownhealth/wearable_derivation.ndjson")?;
    assert_eq!(methods[0]["id"], saved.json["id"]);
    assert_eq!(methods[0]["timezone"], "Europe/Madrid");
    let rows = ndjson(&entries, "ownhealth/wearable_derived_day.ndjson")?;
    assert_eq!(rows[0]["value_numeric"].as_f64(), Some(560.0));
    assert_eq!(rows[0]["source_row"], 2);
    assert!(ndjson(&entries, "ownhealth/wearable_sample.ndjson")?.is_empty());
    let observations = ndjson(&entries, "fhir/Observation.ndjson")?;
    assert_eq!(
        observations[0]["effectivePeriod"]["end"],
        "2026-03-29T22:00:00+00:00"
    );
    assert_eq!(observations[0]["valueQuantity"]["unit"], "count");
    assert!(
        observations[0]["derivedFrom"][0]["reference"]
            .as_str()
            .is_some_and(|s| s.starts_with("DocumentReference/"))
    );
    Ok(())
}
