//! The profile export (`tests/security/test_export_delete.py`, the parts that test `export_profile`;
//! the step-up route and its audit row are lane G's).

use std::collections::BTreeSet;
use std::io::{Cursor, Read};

use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::demo_pdf::{BBox, LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, ObservationIn, commit_observation, retract_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{self, CandidateIn};
use ownhealth_core::testing::TestDb;
use ownhealth_ops::export::export_profile;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn seed_export_quote_page(conn: &mut PgConnection, doc: Uuid, text: &str) -> R {
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
         values ($1, 1, 595, 842, true, $2)",
    )
    .bind(doc)
    .bind(text)
    .execute(conn)
    .await?;
    Ok(())
}

fn obs(profile_id: Uuid, value: &str, day: &str) -> anyhow::Result<ObservationIn> {
    Ok(ObservationIn::from_json(json!({
        "profile_id": profile_id, "printed_name": "Colesterol LDL", "printed_value": value,
        "printed_unit": "mg/dL", "printed_ref_range": "< 130", "value_num": value, "ref_high": "130",
        "loinc": "13457-7", "alias_group": "ldl_c", "unit_ucum": "mg/dL", "value_canonical": value,
        "unit_canonical": "mg/dL", "derivation_version": "test", "effective_at": format!("{day}T08:00:00+00:00"),
    }))?)
}

/// A one-page LabNorte PDF; a random value makes the bytes, and so the blob, unique to the test.
async fn lab_document(
    c: &mut PgConnection,
    blobs: &BlobStore,
    f: &Family,
) -> anyhow::Result<(Uuid, String, Vec<BBox>)> {
    let (pdf, boxes) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-T",
        pages: vec![vec![
            LabRow::new("Colesterol LDL", "97", "mg/dL", "< 130"),
            LabRow::new("Vitamina D", &ownhealth_core::ids::token_hex(3), "ng/mL", "30 - 100").flagged("L"),
        ]],
    });
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let doc = create_document(
        c,
        &NewDocument {
            filename: Some("labnorte.pdf"),
            pages: Some(1),
            ..NewDocument::upload(
                f.household_id,
                Some(f.profile("alex")),
                &sha,
                "application/pdf",
                pdf.len() as i64,
            )
        },
    )
    .await?;
    Ok((doc.id, sha, boxes.into_iter().next().unwrap_or_default()))
}

fn read(z: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    z.by_name(name)?.read_to_end(&mut out)?;
    Ok(out)
}

fn read_optional_utf8(z: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> anyhow::Result<String> {
    let mut f = match z.by_name(name) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(String::new()),
        Err(err) => return Err(err.into()),
    };
    let mut out = Vec::new();
    f.read_to_end(&mut out)?;
    Ok(String::from_utf8(out)?)
}

fn ndjson(bytes: &[u8]) -> anyhow::Result<Vec<Value>> {
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()?)
}

#[tokio::test]
async fn export_zip() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (export)").await?;
    let pid = f.profile("alex");
    // a LabNorte report with one auto-accepted row, one row in review, a manual value later retracted
    let (doc_id, sha, boxes) = lab_document(&mut c, &blobs, &f).await?;
    let run = review::create_extraction_run(&mut c, doc_id, "rules:test", "1", b"t", None, None).await?;
    let cand = |b: BBox, conf: f64, v: &str| -> anyhow::Result<CandidateIn> {
        Ok(CandidateIn {
            page_no: 1,
            bbox: b,
            cells: json!({"value": {"text": v}}),
            row_conf: conf,
            observation: obs(pid, v, "2026-09-14")?,
            effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
            checks: vec![],
        })
    };
    let ok = review::submit_candidate(
        &mut c,
        run,
        &cand(boxes[0], 0.99, "97")?,
        "template_text",
        "matched",
        0.95,
        false,
    )
    .await?;
    let queued = review::submit_candidate(
        &mut c,
        run,
        &cand(boxes[1], 0.5, "24")?,
        "rules_text",
        "matched",
        0.95,
        false,
    )
    .await?;
    assert!(ok.state == "auto_accepted" && queued.state == "in_review");
    let manual = SrcRef::New(SrcIn::manual(Some(f.user("alex"))));
    let m = commit_observation(
        &mut c,
        &obs(pid, "101", "2026-10-01")?,
        &manual,
        CommitOptions::new("person"),
    )
    .await?;
    retract_observation(&mut c, m.id, "typed the wrong value").await?;
    write_audit(
        &mut c,
        &AuditEvent {
            actor_id: Some(f.user("sam")),
            profile_id: Some(pid),
            ..AuditEvent::new("user", "ui", "read")
        },
    )
    .await?;
    // Sam's value must not leak into Alex's export
    let sam = SrcRef::New(SrcIn::manual(Some(f.user("sam"))));
    commit_observation(
        &mut c,
        &obs(f.profile("sam"), "55", "2026-09-14")?,
        &sam,
        CommitOptions::new("person"),
    )
    .await?;

    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let m: Value = serde_json::from_slice(&read(&mut z, "export-manifest.json")?)?;
    assert_eq!(m, manifest);
    assert!(m["format"] == "ownhealth.export/v1" && m["profile"]["slug"] == "alex");
    for f in m["files"].as_array().into_iter().flatten() {
        // every entry is listed with the right hash
        let path = f["path"].as_str().unwrap_or_default();
        assert_eq!(
            hex::encode(Sha256::digest(read(&mut z, path)?)),
            f["sha256"].as_str().unwrap_or_default(),
            "{path}"
        );
    }
    let names: BTreeSet<String> = z
        .file_names()
        .map(|n| n.map(|n| n.into_owned()))
        .collect::<Result<_, _>>()?;
    for want in [
        "fhir/Patient.ndjson",
        "fhir/Observation.ndjson",
        "fhir/DocumentReference.ndjson",
        "fhir/Provenance.ndjson",
        "ownhealth/review_item.ndjson",
        "ownhealth/audit_event.ndjson",
    ] {
        assert!(names.contains(want), "{want} missing from {names:?}");
    }
    // the original upload, byte for byte
    let original = names
        .iter()
        .find(|n| n.starts_with(&format!("files/{sha}/")))
        .cloned()
        .unwrap_or_default();
    assert_eq!(hex::encode(Sha256::digest(read(&mut z, &original)?)), sha);
    let observations = ndjson(&read(&mut z, "fhir/Observation.ndjson")?)?;
    let mut statuses: Vec<String> = observations
        .iter()
        .flat_map(|o| o["meta"]["tag"].as_array().cloned().unwrap_or_default())
        .filter_map(|t| t["code"].as_str().map(str::to_string))
        .collect();
    statuses.sort();
    assert_eq!(statuses, ["current", "retracted"]); // every lifecycle state, marked; nothing of Sam's
    let alex_ids: BTreeSet<String> = sqlx::query_scalar::<_, Uuid>("select id from observation where profile_id = $1")
        .bind(pid)
        .fetch_all(&mut *c)
        .await?
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let got: BTreeSet<String> = observations
        .iter()
        .filter_map(|o| o["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(got, alex_ids);
    assert!(observations.iter().all(|o| {
        o["subject"]["reference"]
            .as_str()
            .is_some_and(|r| r.starts_with("Patient/"))
    }));
    let prov = ndjson(&read(&mut z, "fhir/Provenance.ndjson")?)?;
    let src_id = ok.src_id.unwrap_or_default();
    let cited = prov
        .iter()
        .find(|p| p["extension"][0]["valueString"] == src_id.as_str())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        cited["entity"][0]["what"]["reference"],
        format!("DocumentReference/{doc_id}")
    );
    let loc = cited["extension"]
        .as_array()
        .and_then(|e| e.iter().find(|e| e["url"] == "urn:ownhealth:location"))
        .and_then(|e| e["valueString"].as_str())
        .unwrap_or_default();
    let loc: Value = serde_json::from_str(loc)?;
    assert!(loc["page"] == 1 && loc["bbox"].as_array().map(Vec::len) == Some(4));
    // only Alex's data, and nothing about access control or tokens
    assert!(
        names
            .iter()
            .all(|n| !n.contains("api_token") && !n.contains("profile_grant"))
    );
    let obs_text = String::from_utf8(read(&mut z, "fhir/Observation.ndjson")?)?;
    assert!(!obs_text.contains(&f.profile("sam").to_string()));
    // the manifest is Python's ensure_ascii JSON
    let raw = String::from_utf8(read(&mut z, "export-manifest.json")?)?;
    assert!(raw.is_ascii());
    Ok(())
}

#[tokio::test]
async fn a_missing_blob_is_listed_in_the_manifest() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (export)").await?;
    let (_, sha, _) = lab_document(&mut c, &blobs, &f).await?;
    std::fs::remove_file(dir.path().join("sha256").join(&sha[..2]).join(&sha[2..4]).join(&sha))?; // the row survives, the file is gone
    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut c, &blobs, f.profile("alex"), &mut out, "zip").await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let names: Vec<String> = z
        .file_names()
        .map(|n| n.map(|n| n.into_owned()))
        .collect::<Result<_, _>>()?;
    assert!(names.iter().all(|n| !n.starts_with(&format!("files/{sha}/"))));
    let missing: Vec<&str> = manifest["missing_blobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["source_blob"].as_str())
        .collect();
    assert_eq!(missing, [sha.as_str()]);
    let m: Value = serde_json::from_slice(&read(&mut z, "export-manifest.json")?)?;
    assert!(
        m["missing_blobs"][0]["path"]
            .as_str()
            .is_some_and(|p| p.starts_with(&format!("files/{sha}/")))
    );
    Ok(())
}

#[tokio::test]
async fn an_unknown_format_is_refused() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (export)").await?;
    let err = export_profile(&mut c, &blobs, f.profile("alex"), Cursor::new(Vec::new()), "tar").await;
    assert!(matches!(err, Err(ownhealth_core::Error::Invalid(_))));
    Ok(())
}

/// The export copies blobs and deflates on the runtime: with one worker, a big blob must not stall
/// the other tasks on it (`serve` shares the runtime with the job workers and the MCP server).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_large_export_does_not_stall_the_runtime() -> R {
    use std::io::Read as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (export)").await?;
    let size = 128u64 << 20;
    let bytes = ownhealth_core::ids::token_hex(8).into_bytes();
    let (sha, n) = blobs.put_reader(
        ownhealth_core::blobs::BlobOwner::Reference,
        bytes.as_slice().chain(std::io::repeat(7).take(size)),
    )?;
    create_document(
        &mut c,
        &NewDocument {
            filename: Some("apple-health-export.zip"),
            ..NewDocument::upload(
                f.household_id,
                Some(f.profile("alex")),
                &sha,
                "application/zip",
                n as i64,
            )
        },
    )
    .await?;
    let pid = f.profile("alex");
    let done = Arc::new(AtomicBool::new(false));
    let ticker = tokio::spawn({
        let done = done.clone();
        async move {
            let mut worst = Duration::ZERO;
            while !done.load(Ordering::Relaxed) {
                let t = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                worst = worst.max(t.elapsed());
            }
            worst
        }
    });
    let export = tokio::spawn(async move {
        let out = tempfile::tempfile()?;
        let started = Instant::now();
        export_profile(&mut c, &blobs, pid, out, "zip").await?;
        anyhow::Ok(started.elapsed())
    });
    let took = export.await??;
    done.store(true, Ordering::Relaxed);
    let worst = ticker.await?;
    // blocked, the sleep lasts about as long as the whole copy; the bound is relative so a busy
    // box does not make it flaky
    assert!(
        worst * 4 < took,
        "a 2 ms sleep took {worst:?} while a {took:?} export ran"
    );
    Ok(())
}

/// Each line of a raw table is the whole row, never one column of it. Three exported tables have a
/// column named `t`, and `to_jsonb(t) from <table> t` reads that column, so each of their lines was
/// only a timestamp.
#[tokio::test]
async fn every_raw_line_is_the_whole_row() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (raw lines)").await?;
    let pid = f.profile("alex");
    sqlx::query(
        "with w as (insert into wearable_source (profile_id, provider, device) values ($1, 'garmin', 'Forerunner') \
          returning id), \
         s as (insert into wearable_sample (profile_id, metric, t, v, source_id) \
          select $1, 'hr_resting', '2026-11-20T07:00:00Z', 52, id from w), \
         r as (insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_avg, coverage) \
          select $1, 'hr_resting', id, 'day', '2026-11-20T00:00:00Z', 1, 52, 1 from w) \
         insert into vendor_score (profile_id, provider, category, t, value, qualifier) \
          values ($1, 'garmin', 'body_battery', '2026-11-20T08:00:00Z', 62, 'High')",
    )
    .bind(pid)
    .execute(&mut *c)
    .await?;
    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let raw: Vec<String> = z
        .file_names()
        .map(|n| n.map(|n| n.into_owned()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|n| n.starts_with("ownhealth/"))
        .collect();
    assert!(raw.len() > 3, "{raw:?}");
    for name in &raw {
        for line in ndjson(&read(&mut z, name)?)? {
            assert!(line.is_object(), "{name}: a line is not a row: {line}");
        }
    }
    for (name, keys) in [
        (
            "ownhealth/vendor_score.ndjson",
            &["provider", "category", "t", "value", "qualifier", "source_id"][..],
        ),
        (
            "ownhealth/wearable_sample.ndjson",
            &["metric", "t", "v", "source_id"][..],
        ),
        (
            "ownhealth/wearable_rollup.ndjson",
            &["metric", "bucket", "t", "n", "v_avg", "coverage"][..],
        ),
    ] {
        let lines = ndjson(&read(&mut z, name)?)?;
        assert_eq!(lines.len(), 1, "{name}");
        for k in keys {
            assert!(lines[0].get(*k).is_some(), "{name} has no {k}: {}", lines[0]);
        }
        assert_eq!(lines[0]["profile_id"], json!(pid), "{name}");
    }
    let vs = ndjson(&read(&mut z, "ownhealth/vendor_score.ndjson")?)?;
    assert_eq!(
        (vs[0]["value"].clone(), vs[0]["qualifier"].clone()),
        (json!(62), json!("High"))
    );
    assert_eq!(manifest["counts"]["ownhealth/vendor_score"], json!(1));
    Ok(())
}

/// A FHIR panel is stored on each of its component rows, each with only its own component judged:
/// the ZIP exports each row with only its own part, so no component is exported twice with two
/// judgments. The resource as sent stays in `source_fhir`.
#[tokio::test]
async fn a_panel_row_exports_only_its_own_component() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (panel export)").await?;
    let pid = family.profile("alex");
    let flag = |code: &str| json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation", "code": code}]}]);
    let glucose =
        |value: f64| json!({"value": value, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let panel = json!({
        "resourceType": "Observation", "id": "synthetic-panel-export", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "24323-8"}]},
        "effectiveDateTime": "2026-11-06T08:00:00+00:00",
        "component": [
            {"code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]}, "valueQuantity": glucose(120.0),
             "referenceRange": [{"low": glucose(70.0), "high": glucose(100.0)}], "interpretation": flag("N")},
            {"code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]}, "valueQuantity": glucose(80.0),
             "referenceRange": [{"low": glucose(70.0), "high": glucose(100.0)}], "interpretation": flag("H")},
        ],
    });
    let mut srcs = Vec::new();
    let mut committed_ids = Vec::new();
    for (n, (loinc, value, judged)) in [("2345-7", "120", "H"), ("2339-0", "80", "N")].into_iter().enumerate() {
        let mut row = obs(pid, value, "2026-11-06")?;
        row.loinc = Some(loinc.into());
        row.ref_low = Some(70.into());
        row.ref_high = Some(100.into());
        row.printed_ref_range = Some("70 - 100".into());
        row.interpretation = Some(judged.into());
        row.fhir = Some(ownhealth_core::fhir::Received::new(panel.clone()));
        let src = SrcIn {
            profile_id: Some(pid),
            import_ref: Some(format!(
                "synthetic-bundle/Observation/synthetic-panel-export#component{n}"
            )),
            ..SrcIn::new("fhir_import")
        };
        let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
        let sent: Value = sqlx::query_scalar("select source_fhir from observation where id = $1")
            .bind(committed.id)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(sent, panel, "source_fhir is not the panel as sent");
        srcs.push(committed.src_id);
        committed_ids.push(committed.id.to_string());
    }

    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    let mut judged = std::collections::BTreeMap::new();
    let mut ids = std::collections::BTreeSet::new();
    for (n, src) in srcs.iter().enumerate() {
        let source = format!("urn:ownhealth:src:{src}");
        let matches: Vec<&Value> = exported
            .iter()
            .filter(|r| r["meta"]["source"] == source.as_str())
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly one exported row for component {n}, got {}",
            matches.len()
        );
        let resource = matches[0];
        let exported_id = resource["id"].as_str().expect("id");
        assert_eq!(
            exported_id, committed_ids[n],
            "split panel component {n} must export with its own observation UUID"
        );
        ids.insert(exported_id.to_string());
        let components = resource["component"].as_array().expect("the row's component");
        assert_eq!(
            components.len(),
            1,
            "component {n} row exported other parts: {resource}"
        );
        assert_eq!(components[0]["code"], panel["component"][n]["code"]);
        for c in components {
            let code = c["code"]["coding"][0]["code"].to_string();
            let flag = c["interpretation"][0]["coding"][0]["code"].clone();
            if let Some(other) = judged.insert(code.clone(), flag.clone()) {
                assert_eq!(other, flag, "{code} exported as both {other} and {flag}");
            }
        }
    }
    assert_eq!(
        ids.len(),
        2,
        "split panel rows must have distinct exported ids: {ids:?}"
    );
    assert_eq!(
        judged.values().map(Value::to_string).collect::<Vec<_>>(),
        ["\"N\"", "\"H\""]
    );
    Ok(())
}

/// 4944598058: a FHIR Observation carrying both a root value and one valued component exports
/// each split row with its own distinct observation UUID id.
#[tokio::test]
async fn root_and_single_component_export_with_distinct_ids() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (root+comp export)").await?;
    let pid = family.profile("alex");

    let qty = |v: f64| json!({"value": v, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let panel = json!({
        "resourceType": "Observation",
        "id": "root-plus-one-comp",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "effectiveDateTime": "2026-11-06T08:00:00+00:00",
        "valueQuantity": qty(120.0),
        "component": [{
            "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
            "valueQuantity": qty(80.0),
        }],
    });
    let mut expected = Vec::new();
    for (import_ref, loinc, value) in [
        ("bundle/Observation/root-plus-one-comp", "2345-7", "120"),
        ("bundle/Observation/root-plus-one-comp#component0", "2339-0", "80"),
    ] {
        let mut row = obs(pid, value, "2026-11-06")?;
        row.loinc = Some(loinc.into());
        row.fhir = Some(ownhealth_core::fhir::Received::new(panel.clone()));
        let src = SrcIn {
            profile_id: Some(pid),
            import_ref: Some(import_ref.into()),
            ..SrcIn::new("fhir_import")
        };
        let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
        expected.push((committed.src_id, committed.id.to_string()));
    }
    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    assert_eq!(exported.len(), 2, "expected 2 exported observations: {exported:?}");
    for (src_id, obs_id) in &expected {
        let source = format!("urn:ownhealth:src:{src_id}");
        let res = exported
            .iter()
            .find(|r| r["meta"]["source"] == source.as_str())
            .expect("exported row");
        assert_eq!(
            res["id"].as_str(),
            Some(obs_id.as_str()),
            "root+component split row must export with its own observation UUID: {res}"
        );
    }
    Ok(())
}

/// Round 9 item I (root-with-value branch): a split panel whose root row has its own value keeps
/// 2 exported Observations (each under its own observation UUID), and the root row adds
/// `hasMember` pointing at the component row's UUID.
#[tokio::test]
async fn root_with_value_split_panel_adds_has_member_to_component_uuids() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (root+comp hasMember)").await?;
    let pid = family.profile("alex");

    let qty = |v: f64| json!({"value": v, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let panel = json!({
        "resourceType": "Observation",
        "id": "root-plus-one-comp-hm",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "effectiveDateTime": "2026-11-06T08:00:00+00:00",
        "valueQuantity": qty(120.0),
        "component": [{
            "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
            "valueQuantity": qty(80.0),
        }],
    });
    let mut ids = Vec::new();
    for (import_ref, loinc, value) in [
        ("bundle/Observation/root-plus-one-comp-hm", "2345-7", "120"),
        ("bundle/Observation/root-plus-one-comp-hm#component0", "2339-0", "80"),
    ] {
        let mut row = obs(pid, value, "2026-11-06")?;
        row.loinc = Some(loinc.into());
        row.fhir = Some(ownhealth_core::fhir::Received::new(panel.clone()));
        let src = SrcIn {
            profile_id: Some(pid),
            import_ref: Some(import_ref.into()),
            ..SrcIn::new("fhir_import")
        };
        let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
        ids.push(committed.id.to_string());
    }
    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    assert_eq!(
        exported.len(),
        2,
        "root-with-value split panel must emit 2 rows, no extra wrapper"
    );
    let root = exported
        .iter()
        .find(|r| r["id"].as_str() == Some(ids[0].as_str()))
        .expect("root observation exported under its own UUID");
    assert_eq!(root["valueQuantity"]["value"].as_f64(), Some(120.0));
    assert_eq!(
        root["hasMember"],
        json!([{"reference": format!("Observation/{}", ids[1])}]),
        "root-with-value row must add hasMember pointing at component UUID: {root}"
    );
    Ok(())
}

/// Round 10 M1: re-importing the same bundle tag (same `base_ref`) on a second document (e.g. a
/// connector re-pull or retract-then-re-pull) must export BOTH root-with-value rows (never
/// overwrite `panel.root`) and isolate each document's `hasMember` to its own components, for both
/// root-with-value and valueless split panels.
#[tokio::test]
async fn reimported_same_bundle_tag_with_root_value_exports_both_roots_and_isolated_members() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (panel reimport M1)").await?;
    let pid = family.profile("alex");

    let mut docs = Vec::new();
    for tag in ["bundle-v1", "bundle-v2"] {
        let bytes = tag.as_bytes();
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(pid), bytes)?;
        let new_doc = NewDocument::upload(
            family.household_id,
            Some(pid),
            &sha,
            "application/fhir+json",
            bytes.len() as i64,
        );
        docs.push(create_document(&mut c, &new_doc).await?.id);
    }

    let qty = |v: f64| {
        json!({
            "value": v,
            "unit": "mg/dL",
            "system": "http://unitsofmeasure.org",
            "code": "mg/dL",
        })
    };
    let mut rv_roots = Vec::new();
    let mut rv_comps = Vec::new();
    let mut vp_comps: Vec<Vec<String>> = Vec::new();

    for (idx, doc_id) in docs.iter().enumerate() {
        let root_val = if idx == 0 { 120.0 } else { 130.0 };
        let comp_val = if idx == 0 { 80.0 } else { 85.0 };
        let rv_panel = json!({
            "resourceType": "Observation",
            "id": "same-rv-panel",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
            "effectiveDateTime": "2026-11-06T08:00:00+00:00",
            "valueQuantity": qty(root_val),
            "component": [{
                "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
                "valueQuantity": qty(comp_val),
            }],
        });
        let mut pair = Vec::new();
        for (import_ref, loinc, value) in [
            ("same-tag/Observation/same-rv-panel", "2345-7", root_val.to_string()),
            (
                "same-tag/Observation/same-rv-panel#component0",
                "2339-0",
                comp_val.to_string(),
            ),
        ] {
            let mut row = obs(pid, &value, "2026-11-06")?;
            row.loinc = Some(loinc.into());
            row.fhir = Some(ownhealth_core::fhir::Received::new(rv_panel.clone()));
            let src = SrcIn {
                profile_id: Some(pid),
                document_id: Some(*doc_id),
                import_ref: Some(import_ref.into()),
                ..SrcIn::new("fhir_import")
            };
            let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
            pair.push(committed.id.to_string());
        }
        rv_roots.push(pair[0].clone());
        rv_comps.push(pair[1].clone());

        let vp_panel = json!({
            "resourceType": "Observation",
            "id": "same-vp-panel",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
            "effectiveDateTime": "2026-11-06T08:00:00+00:00",
            "component": [
                {
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                    "valueQuantity": qty(root_val),
                },
                {
                    "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]},
                    "valueQuantity": qty(comp_val),
                },
            ],
        });
        let mut vp_ids = Vec::new();
        for (import_ref, loinc, value) in [
            (
                "same-tag/Observation/same-vp-panel#component0",
                "8480-6",
                root_val.to_string(),
            ),
            (
                "same-tag/Observation/same-vp-panel#component1",
                "8462-4",
                comp_val.to_string(),
            ),
        ] {
            let mut row = obs(pid, &value, "2026-11-06")?;
            row.loinc = Some(loinc.into());
            row.fhir = Some(ownhealth_core::fhir::Received::new(vp_panel.clone()));
            let src = SrcIn {
                profile_id: Some(pid),
                document_id: Some(*doc_id),
                import_ref: Some(import_ref.into()),
                ..SrcIn::new("fhir_import")
            };
            let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
            vp_ids.push(committed.id.to_string());
        }
        vp_comps.push(vp_ids);
    }

    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;

    // Both root-with-value rows must be exported, each pointing ONLY to its own document's component.
    for idx in 0..2 {
        let root = exported
            .iter()
            .find(|r| r["id"].as_str() == Some(rv_roots[idx].as_str()))
            .unwrap_or_else(|| panic!("root-with-value doc {idx} missing from export (overwritten?): {exported:?}"));
        assert_eq!(
            root["hasMember"],
            json!([{"reference": format!("Observation/{}", rv_comps[idx])}]),
            "root-with-value doc {idx} must list only its own document's component: {root}"
        );
    }

    // Both valueless panel wrappers must be exported separately, each holding ONLY its own 2 members.
    let wrappers: Vec<&Value> = exported
        .iter()
        .filter(|r| {
            r["identifier"].as_array().is_some_and(|ids| {
                ids.iter()
                    .any(|i| i["system"] == "urn:ownhealth:fhir-id" && i["value"] == "same-vp-panel")
            })
        })
        .collect();
    assert_eq!(
        wrappers.len(),
        2,
        "each document's valueless panel must export its own wrapper (never merged): {wrappers:?}"
    );
    for w in &wrappers {
        let members: Vec<&str> = w["hasMember"]
            .as_array()
            .expect("wrapper hasMember")
            .iter()
            .filter_map(|m| m["reference"].as_str())
            .collect();
        assert_eq!(
            members.len(),
            2,
            "wrapper must hold only its own document's 2 members, not mixed versions: {w}"
        );
    }
    Ok(())
}

/// Round 10 m5: `hasMember` on a split panel lists only current members (matching the root's
/// version) and excludes any retracted component.
#[tokio::test]
async fn split_panel_has_member_excludes_retracted_component() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (panel retracted member m5)").await?;
    let pid = family.profile("alex");

    let qty = |v: f64| {
        json!({
            "value": v,
            "unit": "mg/dL",
            "system": "http://unitsofmeasure.org",
            "code": "mg/dL",
        })
    };
    let rv_panel = json!({
        "resourceType": "Observation",
        "id": "panel-retract-rv",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "effectiveDateTime": "2026-11-06T08:00:00+00:00",
        "valueQuantity": qty(120.0),
        "component": [
            {
                "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
                "valueQuantity": qty(80.0),
            },
            {
                "code": {"coding": [{"system": "http://loinc.org", "code": "2340-8"}]},
                "valueQuantity": qty(90.0),
            },
        ],
    });
    let mut ids = Vec::new();
    for (import_ref, loinc, value) in [
        ("retract-tag/Observation/panel-retract-rv", "2345-7", "120"),
        ("retract-tag/Observation/panel-retract-rv#component0", "2339-0", "80"),
        ("retract-tag/Observation/panel-retract-rv#component1", "2340-8", "90"),
    ] {
        let mut row = obs(pid, value, "2026-11-06")?;
        row.loinc = Some(loinc.into());
        row.fhir = Some(ownhealth_core::fhir::Received::new(rv_panel.clone()));
        let src = SrcIn {
            profile_id: Some(pid),
            import_ref: Some(import_ref.into()),
            ..SrcIn::new("fhir_import")
        };
        let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
        ids.push(committed.id);
    }
    sqlx::query("update observation set status = 'retracted' where id = $1")
        .bind(ids[2])
        .execute(&mut *c)
        .await?;

    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    let root = exported
        .iter()
        .find(|r| r["id"].as_str() == Some(ids[0].to_string().as_str()))
        .expect("root observation exported");
    assert_eq!(
        root["hasMember"],
        json!([{"reference": format!("Observation/{}", ids[1])}]),
        "hasMember must exclude retracted component: {root}"
    );
    Ok(())
}

/// CR 4964162999: split panel components must merge into an existing `hasMember` array (preserving
/// links to standalone Observations) and deduplicate references instead of replacing `hasMember`.
#[tokio::test]
async fn split_panel_merges_and_dedups_existing_has_member() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (panel merge hasMember)").await?;
    let pid = family.profile("alex");

    let qty = |v: f64| {
        json!({
            "value": v,
            "unit": "mg/dL",
            "system": "http://unitsofmeasure.org",
            "code": "mg/dL",
        })
    };
    let panel = json!({
        "resourceType": "Observation",
        "id": "panel-with-existing-hm",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "effectiveDateTime": "2026-11-06T08:00:00+00:00",
        "hasMember": [
            {"reference": "Observation/standalone-obs-1"},
            {"reference": "Observation/standalone-obs-1"}
        ],
        "valueQuantity": qty(120.0),
        "component": [{
            "code": {"coding": [{"system": "http://loinc.org", "code": "2339-0"}]},
            "valueQuantity": qty(80.0),
        }],
    });
    let mut ids = Vec::new();
    for (import_ref, loinc, value) in [
        ("merge-hm/Observation/panel-with-existing-hm", "2345-7", "120"),
        ("merge-hm/Observation/panel-with-existing-hm#component0", "2339-0", "80"),
    ] {
        let mut row = obs(pid, value, "2026-11-06")?;
        row.loinc = Some(loinc.into());
        row.fhir = Some(ownhealth_core::fhir::Received::new(panel.clone()));
        let src = SrcIn {
            profile_id: Some(pid),
            import_ref: Some(import_ref.into()),
            ..SrcIn::new("fhir_import")
        };
        let committed = commit_observation(&mut c, &row, &SrcRef::New(src), CommitOptions::new("auto")).await?;
        ids.push(committed.id.to_string());
    }

    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    let root = exported
        .iter()
        .find(|r| r["id"].as_str() == Some(ids[0].as_str()))
        .expect("root observation exported");
    let refs: Vec<&str> = root["hasMember"]
        .as_array()
        .expect("hasMember array")
        .iter()
        .filter_map(|m| m["reference"].as_str())
        .collect();
    let comp_ref = format!("Observation/{}", ids[1]);
    assert_eq!(
        refs,
        vec!["Observation/standalone-obs-1", comp_ref.as_str()],
        "existing duplicate hasMember must be deduped in order and merged with split component: {root}"
    );
    Ok(())
}

#[tokio::test]
async fn observation_fhir_keeps_its_effective_time_in_profile_export() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (observation export)").await?;
    let pid = family.profile("alex");
    let manual = SrcRef::New(SrcIn::manual(Some(family.user("alex"))));
    let mut input = obs(pid, "98", "2026-11-06")?;
    input.effective_at = chrono::DateTime::parse_from_rfc3339("2026-11-06T12:00:00+00:00")?;
    let dated = commit_observation(
        &mut c,
        &input,
        &manual,
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    input.effective_at = chrono::DateTime::parse_from_rfc3339("2026-11-06T00:30:00+02:00")?;
    let timed = commit_observation(
        &mut c,
        &input,
        &manual,
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let supplied = json!({
        "resourceType": "Observation",
        "status": "final",
        "code": {"text": "Synthetic imported observation"},
        "effectiveDateTime": "2026-11",
    });
    input.fhir = Some(ownhealth_core::fhir::Received::new(supplied.clone()));
    // the importer reads "2026-11" as an unspecified time at its first instant; while the row says
    // that, the resource keeps its own partial date
    input.effective_at = chrono::DateTime::parse_from_rfc3339("2026-11-01T00:00:00+00:00")?;
    let imported = commit_observation(
        &mut c,
        &input,
        &manual,
        CommitOptions {
            effective_precision: EffectivePrecision::Unspecified,
            ..CommitOptions::new("import")
        },
    )
    .await?;
    let (sent, stored): (Value, Value) = sqlx::query_as("select source_fhir, fhir from observation where id = $1")
        .bind(imported.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(sent, supplied);
    assert_eq!(stored["effectiveDateTime"], "2026-11", "{stored}");
    // a row dated otherwise than its resource stores its own date
    input.effective_at = chrono::DateTime::parse_from_rfc3339("2026-11-06T12:00:00+00:00")?;
    let redated = commit_observation(
        &mut c,
        &input,
        &manual,
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("import")
        },
    )
    .await?;

    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let exported = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    for (id, expected) in [
        (dated.id, "2026-11-06"),
        (timed.id, "2026-11-06T00:30:00+02:00"),
        (imported.id, "2026-11"),
        (redated.id, "2026-11-06"),
    ] {
        let id = id.to_string();
        let resource = exported
            .iter()
            .find(|row| row["id"] == id)
            .ok_or_else(|| anyhow::anyhow!("missing exported observation {id}"))?;
        assert_eq!(resource["effectiveDateTime"], expected, "{resource}");
    }
    Ok(())
}

#[tokio::test]
async fn profile_export_includes_cycle_entries_in_every_lifecycle_state() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry, correct_cycle_entry, retract_cycle_entry};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (cycle export)").await?;
    let profile_id = family.profile("alex");
    let user = family.user("alex");
    let perm = effective_permission(&mut tx, &Principal::session(user, family.household_id), profile_id).await?;
    let source = SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        ..SrcIn::manual(Some(user))
    });
    let mut input: CycleEntryIn = serde_json::from_value(json!({
        "profile_id": profile_id, "date": "2026-09-01", "flow": "medium", "note": "Synthetic cycle entry",
    }))?;
    let old = add_cycle_entry(&mut tx, &perm, &input, &source, "person").await?;
    input.flow = Some("light".into());
    let current = correct_cycle_entry(
        &mut tx,
        &perm,
        old.id,
        &input,
        None,
        &source,
        "person",
        "Corrected flow",
    )
    .await?;
    input.date = input.date.succ_opt().expect("next day");
    let retracted = add_cycle_entry(&mut tx, &perm, &input, &source, "person").await?;
    retract_cycle_entry(&mut tx, &perm, retracted.id, "Removed duplicate").await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    let manifest = export_profile(&mut c, &blobs, profile_id, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let rows = ndjson(&read(&mut zip, "ownhealth/cycle_entry.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/cycle_entry"], 3);
    assert_eq!(rows.len(), 3);
    for (id, status) in [
        (old.id, "superseded"),
        (current.id, "current"),
        (retracted.id, "retracted"),
    ] {
        let row = rows.iter().find(|row| row["id"] == json!(id)).expect("cycle entry");
        assert_eq!(row["status"], status);
        assert_eq!(row["note"], "Synthetic cycle entry");
    }
    Ok(())
}

#[tokio::test]
async fn profile_export_includes_quotes_from_its_own_note_versions() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteCorrection, NoteIn, NoteQuote, add_note, correct_note};
    use ownhealth_core::provenance::create_src;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (note quote export)").await?;
    tx.commit().await?;
    let mut alex_quotes = Vec::new();
    let mut alex_citations: Vec<(uuid::Uuid, String)> = Vec::new();
    // One transaction per person, as their requests run: filing Sam's report after Alex's note locked
    // Alex's document would be out of the lock order.
    for name in ["alex", "sam"] {
        let mut tx = db.pool.begin().await?;
        let profile_id = family.profile(name);
        let user = family.user(name);
        let perm = effective_permission(&mut tx, &Principal::session(user, family.household_id), profile_id).await?;
        let pdf = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf");
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), pdf)?;
        let mut new_doc = NewDocument::upload(
            family.household_id,
            Some(profile_id),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        );
        new_doc.pages = Some(1);
        let doc = create_document(&mut tx, &new_doc).await?;
        seed_export_quote_page(&mut tx, doc.id, "Synthetic excerpt. Corrected synthetic excerpt").await?;
        let citation = create_src(
            &mut tx,
            &SrcIn {
                profile_id: Some(profile_id),
                document_id: Some(doc.id),
                page_no: Some(1),
                bbox: Some([0.1, 0.2, 0.8, 0.3]),
                ..SrcIn::new("document_region")
            },
        )
        .await?;
        let source = SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user))
        });
        let mut input: NoteIn = serde_json::from_value(json!({
            "profile_id": profile_id, "kind": "note", "body": "Synthetic note",
            "quotes": [{"src_id": citation, "page_no": 1, "quoted_text": "Synthetic excerpt"}],
            "sources": [citation]
        }))?;
        let original = add_note(
            &mut tx,
            &blobs,
            &perm,
            &ownhealth_core::testing::OpensEverySource,
            &input,
            &source,
            None,
            true,
        )
        .await?;
        if name == "alex" {
            alex_citations.push((original.note.id, citation.clone()));
            alex_quotes.extend(original.quotes);
            input.quotes[0].quoted_text = "Corrected synthetic excerpt".into();
            let corrected = correct_note(
                &mut tx,
                &blobs,
                &perm,
                &ownhealth_core::testing::OpensEverySource,
                original.note.id,
                NoteCorrection {
                    input: &input,
                    sensitivity_override: None,
                    reason: "Corrected excerpt",
                    keep_quotes: false,
                    sources: None,
                },
                &source,
                true,
            )
            .await?;
            alex_citations.push((corrected.note.id, citation.clone()));
            alex_quotes.extend(corrected.quotes);
        }
        tx.commit().await?;
    }

    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(
        &mut *db.pool.acquire().await?,
        &blobs,
        family.profile("alex"),
        &mut out,
        "zip",
    )
    .await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let rows = ndjson(&read(&mut zip, "ownhealth/note_quote.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/note_quote"], 2);
    assert_eq!(rows.len(), 2);
    for quote in alex_quotes {
        let row = rows.iter().find(|row| row["id"] == json!(quote.id)).expect("quote");
        assert_eq!(serde_json::from_value::<NoteQuote>(row.clone())?, quote);
    }
    // Each version keeps its own citations; the other profile's are not in this export.
    let cited = ndjson(&read(&mut zip, "ownhealth/note_source.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/note_source"], 2);
    let mut cited: Vec<(String, String)> = cited
        .iter()
        .map(|row| {
            (
                row["note_id"].as_str().unwrap_or_default().to_owned(),
                row["src_id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let mut want: Vec<(String, String)> = alex_citations
        .into_iter()
        .map(|(note, src)| (note.to_string(), src))
        .collect();
    cited.sort();
    want.sort();
    assert_eq!(cited, want);
    Ok(())
}

#[tokio::test]
async fn profile_export_excludes_note_quotes_after_document_move() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::notes::{NoteIn, NoteQuote, add_note};
    use ownhealth_core::provenance::create_src;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (moved quote export)").await?;
    let alex = family.profile("alex");
    let sam = family.profile("sam");
    let user = family.user("alex");
    let perm = effective_permission(&mut tx, &Principal::session(user, family.household_id), alex).await?;
    let base_pdf = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf");
    let mut docs = Vec::new();
    let mut cits = Vec::new();
    for idx in 0..3u8 {
        let mut pdf = base_pdf.to_vec();
        pdf.extend_from_slice(format!("\n%synthetic-{idx}\n").as_bytes());
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &pdf)?;
        let mut new_doc = NewDocument::upload(
            family.household_id,
            Some(alex),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        );
        new_doc.pages = Some(1);
        let doc = create_document(&mut tx, &new_doc).await?;
        let text = ["Staying excerpt", "Moved excerpt", "Retracted excerpt"][usize::from(idx)];
        seed_export_quote_page(&mut tx, doc.id, text).await?;
        let cit = create_src(
            &mut tx,
            &SrcIn {
                profile_id: Some(alex),
                document_id: Some(doc.id),
                page_no: Some(1),
                bbox: Some([0.1, 0.2, 0.8, 0.3]),
                label: Some(format!("Synthetic LabNorte report {idx}")),
                ..SrcIn::new("document_region")
            },
        )
        .await?;
        docs.push(doc.id);
        cits.push(cit);
    }
    let source = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    });
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": alex, "kind": "note", "body": "Synthetic note",
        "quotes": [
            {"src_id": cits[0], "page_no": 1, "quoted_text": "Staying excerpt"},
            {"src_id": cits[1], "page_no": 1, "quoted_text": "Moved excerpt"},
            {"src_id": cits[2], "page_no": 1, "quoted_text": "Retracted excerpt"}
        ]
    }))?;
    let note = add_note(
        &mut tx,
        &blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &source,
        None,
        true,
    )
    .await?;
    let staying_quote = note.quotes[0].clone();

    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(docs[1])
        .execute(&mut *tx)
        .await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(docs[2])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut *db.pool.acquire().await?, &blobs, alex, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let rows = ndjson(&read(&mut zip, "ownhealth/note_quote.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/note_quote"], 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(serde_json::from_value::<NoteQuote>(rows[0].clone())?, staying_quote);

    let provenance = ndjson(&read(&mut zip, "fhir/Provenance.ndjson")?)?;
    let find_prov = |src_id: &str| {
        provenance
            .iter()
            .find(|p| p["id"] == json!(src_id.replace('_', "-")))
            .cloned()
            .expect("provenance entry")
    };
    let staying_prov = find_prov(&cits[0]);
    let moved_prov = find_prov(&cits[1]);
    let retracted_prov = find_prov(&cits[2]);

    assert_eq!(
        staying_prov["entity"][0]["what"]["reference"],
        format!("DocumentReference/{}", docs[0])
    );
    assert!(
        staying_prov["extension"]
            .as_array()
            .expect("ext")
            .iter()
            .any(|e| e["url"] == "urn:ownhealth:location"),
        "{staying_prov}"
    );
    assert_eq!(
        retracted_prov["entity"][0]["what"]["reference"],
        format!("DocumentReference/{}", docs[2])
    );

    assert!(
        moved_prov.get("entity").is_none(),
        "moved document provenance must omit DocumentReference entity: {moved_prov}"
    );
    assert!(
        moved_prov["extension"]
            .as_array()
            .expect("ext")
            .iter()
            .all(|e| e["url"] != "urn:ownhealth:location"),
        "moved document provenance must omit location extension: {moved_prov}"
    );
    assert!(
        !moved_prov.to_string().contains(&docs[1].to_string()),
        "moved document provenance leaked document id: {moved_prov}"
    );

    let srcs = ndjson(&read(&mut zip, "ownhealth/src.ndjson")?)?;
    let find_src = |src_id: &str| {
        srcs.iter()
            .find(|s| s["id"] == json!(src_id))
            .cloned()
            .expect("src entry")
    };
    let staying_src = find_src(&cits[0]);
    let moved_src = find_src(&cits[1]);
    let retracted_src = find_src(&cits[2]);

    assert_eq!(staying_src["document_id"], json!(docs[0].to_string()));
    assert_eq!(staying_src["page_no"], json!(1));
    assert!(staying_src.get("bbox").is_some_and(|v| !v.is_null()));
    assert_eq!(retracted_src["document_id"], json!(docs[2].to_string()));

    assert_eq!(moved_src["id"], json!(cits[1]));
    assert!(
        moved_src.get("document_id").is_none(),
        "moved src row must omit document_id: {moved_src}"
    );
    assert!(
        moved_src.get("page_no").is_none(),
        "moved src row must omit page_no: {moved_src}"
    );
    assert!(
        moved_src.get("bbox").is_none(),
        "moved src row must omit bbox: {moved_src}"
    );
    assert!(
        !moved_src.to_string().contains(&docs[1].to_string()),
        "moved src row leaked document id: {moved_src}"
    );
    let mut tx = db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, sam).await?;
    tx.commit().await?;
    let mut out = Cursor::new(Vec::new());
    export_profile(&mut *db.pool.acquire().await?, &blobs, alex, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let srcs = ndjson(&read(&mut zip, "ownhealth/src.ndjson")?)?;
    let detached = srcs
        .iter()
        .find(|row| row["id"] == json!(cits[1]))
        .expect("detached source handle");
    for field in ["label", "page_no", "bbox", "document_id"] {
        assert!(detached.get(field).is_none(), "{detached}");
    }
    let retained = srcs
        .iter()
        .find(|row| row["id"] == json!(cits[0]))
        .expect("retained source handle");
    assert_eq!(retained["label"], "Synthetic LabNorte report 0");
    assert_eq!(ndjson(&read(&mut zip, "ownhealth/note_quote.ndjson")?)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn export_scrubs_moved_review_items_src_labels_and_medication_labels() -> R {
    use ownhealth_core::provenance::create_src;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (moved export scrub)").await?;
    let alex = family.profile("alex");
    let sam = family.profile("sam");
    let user = family.user("alex");
    let base_pdf = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf");

    let mut docs = Vec::new();
    let mut cits = Vec::new();
    for (idx, label) in [(0u8, "LabSur · 2026-09-10 · p1"), (1u8, "LabNorte · 2026-09-14 · p2")] {
        let mut pdf = base_pdf.to_vec();
        pdf.extend_from_slice(format!("\n%synthetic-scrub-{idx}\n").as_bytes());
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &pdf)?;
        let mut new_doc = NewDocument::upload(
            family.household_id,
            Some(alex),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        );
        new_doc.pages = Some(2);
        let doc = create_document(&mut tx, &new_doc).await?;
        let cit = create_src(
            &mut tx,
            &SrcIn {
                profile_id: Some(alex),
                document_id: Some(doc.id),
                page_no: Some(2),
                bbox: Some([0.1, 0.2, 0.8, 0.3]),
                label: Some(label.into()),
                ..SrcIn::new("document_region")
            },
        )
        .await?;
        docs.push(doc.id);
        cits.push(cit);
    }

    // Dismissed review items on staying vs moved documents.
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, payload, status) \
         values ($1, $2, 'candidate_row', $3, $4, 'dismissed'), \
                ($1, $2, 'candidate_row', $5, $6, 'dismissed')",
    )
    .bind(family.household_id)
    .bind(alex)
    .bind(docs[0])
    .bind(json!({"printed_name": "LDL", "value": "110", "page_no": 1, "bbox": [0.1, 0.1, 0.2, 0.2]}))
    .bind(docs[1])
    .bind(json!({"printed_name": "LDL", "value": "142", "page_no": 2, "bbox": [0.1, 0.2, 0.8, 0.3]}))
    .execute(&mut *tx)
    .await?;

    // Medication statement with label photos on staying and moved documents.
    let medication = ownhealth_core::records::RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "name": "Synthetic Statin"}),
    )?;
    let med_id = ownhealth_core::records::add_record(
        &mut tx,
        &medication,
        &SrcRef::New(SrcIn::manual(Some(user))),
        ownhealth_core::records::RecordOptions::new("person"),
    )
    .await?
    .id;
    sqlx::query("insert into medication_label (medication_id, document_id) values ($1, $2), ($1, $3)")
        .bind(med_id)
        .bind(docs[0])
        .bind(docs[1])
        .execute(&mut *tx)
        .await?;

    // Move second document from Alex to Sam.
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(docs[1])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut *db.pool.acquire().await?, &blobs, alex, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;

    // 1. src.ndjson scrubs label along with document_id, page_no, bbox.
    let srcs = ndjson(&read(&mut zip, "ownhealth/src.ndjson")?)?;
    let staying_src = srcs.iter().find(|s| s["id"] == json!(cits[0])).expect("staying src");
    let moved_src = srcs.iter().find(|s| s["id"] == json!(cits[1])).expect("moved src");
    assert_eq!(staying_src["label"], json!("LabSur · 2026-09-10 · p1"));
    assert!(
        moved_src.get("label").is_none(),
        "moved src row must omit label: {moved_src}"
    );
    assert!(
        !moved_src.to_string().contains("LabNorte"),
        "moved src row leaked region label: {moved_src}"
    );

    // 2. review_item.ndjson omits review items pointing at moved documents.
    let reviews = ndjson(&read(&mut zip, "ownhealth/review_item.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/review_item"], json!(1));
    assert_eq!(reviews.len(), 1, "moved review_item leaked: {reviews:?}");
    assert_eq!(reviews[0]["document_id"], json!(docs[0].to_string()));
    assert!(
        !reviews[0].to_string().contains(&docs[1].to_string()),
        "review_item leaked moved document id: {:?}",
        reviews[0]
    );

    assert_eq!(manifest["counts"]["MedicationStatement"], 1);
    let meds = ndjson(&read(&mut zip, "fhir/MedicationStatement.ndjson")?)?;
    assert!(meds.iter().any(|row| row["id"] == json!(med_id)));

    // 3. medication_label.ndjson omits moved document UUIDs.
    let labels = ndjson(&read(&mut zip, "ownhealth/medication_label.ndjson")?)?;
    assert_eq!(manifest["counts"]["ownhealth/medication_label"], json!(1));
    assert_eq!(labels.len(), 1, "moved medication_label leaked: {labels:?}");
    assert_eq!(labels[0]["document_id"], json!(docs[0].to_string()));
    Ok(())
}

#[tokio::test]
async fn an_export_does_not_cite_the_link_for_a_correction_from_another_profile() -> R {
    use ownhealth_core::family::{self, MemberIn};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let household = create_rivera_family(&mut conn, "Rivera (ancestor export)").await?;
    let alex = household.profile("alex");
    let sam = household.profile("sam");
    let actor = household.user("alex");
    let mut facts = MemberIn::new(alex, "GGRFTH");
    facts.deceased = true;
    let manual = |profile| {
        SrcRef::New(SrcIn {
            profile_id: Some(profile),
            ..SrcIn::manual(Some(actor))
        })
    };
    let link = family::ancestors::create(&mut conn, &facts, &manual(alex), "person", Some(actor)).await?;
    let relative = family::get(&mut conn, link.id).await?.expect("Alex's link");
    family::ancestors::link_descendant(&mut conn, &relative, sam, "GGRFTH", false, actor, &manual(sam)).await?;
    let sam_link = family::list(&mut conn, sam, true).await?.pop().expect("Sam's link");

    facts.sex_at_birth = Some("unknown".into());
    facts.display_name = Some("Corrected Rivera".into());
    let (_, citation) =
        family::ancestors::correct_from(&mut conn, &relative, &facts, actor, &manual(alex), "corrected")
            .await?
            .expect("correction authored");
    for (profile, expected) in [
        (alex, json!(format!("urn:ownhealth:src:{citation}"))),
        (sam, Value::Null),
    ] {
        let mut out = Cursor::new(Vec::new());
        export_profile(&mut conn, &blobs, profile, &mut out, "zip").await?;
        let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
        let family = ndjson(&read(&mut zip, "fhir/FamilyMemberHistory.ndjson")?)?;
        assert_eq!(family.len(), 1);
        assert_eq!(family[0]["name"], "Corrected Rivera");
        if profile == sam {
            let provenance = ndjson(&read(&mut zip, "fhir/Provenance.ndjson")?)?;
            let source = provenance
                .iter()
                .find(|p| p["extension"][0] == json!({"url": "urn:ownhealth:src", "valueString": sam_link.src_id}))
                .expect("Sam's link source");
            assert_eq!(source["target"], json!([{"reference": format!("Patient/{sam}")}]));
        }
        assert_eq!(family[0]["meta"]["source"], expected, "{family:?}");
    }
    Ok(())
}

#[tokio::test]
async fn an_export_omits_family_proposals_whose_evidence_moved_away() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::review::{ChangeDraft, ChangeOp, MCP_CHANGE_KIND, McpChange, ReviewItemIn, create_item};
    use serde_json::Map;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let household = create_rivera_family(&mut conn, "Rivera (family proposal export)").await?;
    let alex = household.profile("alex");
    let sam = household.profile("sam");
    let actor = household.user("alex");
    let mut docs = Vec::new();
    for idx in 0..2u8 {
        let bytes = format!("%PDF-1.4\n%synthetic family evidence {idx}\n");
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), bytes.as_bytes())?;
        let new_doc = NewDocument::upload(
            household.household_id,
            Some(alex),
            &sha,
            "application/pdf",
            bytes.len() as i64,
        );
        docs.push(create_document(&mut conn, &new_doc).await?.id);
    }
    let (staying, moving) = (docs[0], docs[1]);
    let mut facts = MemberIn::new(alex, "GGRFTH");
    facts.deceased = true;
    let link = family::ancestors::create(
        &mut conn,
        &facts,
        &SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(actor))
        }),
        "person",
        Some(actor),
    )
    .await?;
    let ancestor = family::get(&mut conn, link.id)
        .await?
        .and_then(|member| member.ancestor_id)
        .expect("shared relative");
    let shared: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (ancestor_id, blob_sha256, mime, size_bytes)
         select $1, blob_sha256, mime, size_bytes from document where id = $2 returning id",
    )
    .bind(ancestor)
    .bind(staying)
    .fetch_one(&mut *conn)
    .await?;

    // Family proposals keep their evidence in the payload, not in document_id or context_documents.
    let mut proposals = Vec::new();
    for (field, doc) in [
        ("attach_document_ids", staying),
        ("attach_document_ids", moving),
        ("detach_document_ids", shared),
    ] {
        let mut fields = Map::new();
        fields.insert("relationship".into(), json!("MTH"));
        fields.insert(field.into(), json!([doc]));
        let change = McpChange {
            draft: ChangeDraft {
                record_kind: family::TABLE.into(),
                op: ChangeOp::Add,
                target: None,
                reason: None,
                fields: Some(fields),
                based_on: Vec::new(),
            },
            category: "read:records".into(),
            sensitive: false,
            manage: false,
            checks: Vec::new(),
            previous_fields: Map::new(),
            next_fields: None,
            required_documents: vec![doc],
            replaces_note: None,
            unassessed_checks: None,
        };
        let item = ReviewItemIn {
            kind: MCP_CHANGE_KIND.into(),
            household_id: Some(household.household_id),
            profile_id: Some(alex),
            payload: serde_json::to_value(&change)?,
            ..ReviewItemIn::default()
        };
        proposals.push(create_item(&mut conn, &item).await?);
    }
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(moving)
        .execute(&mut *conn)
        .await?;

    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut conn, &blobs, alex, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let reviews = ndjson(&read(&mut zip, "ownhealth/review_item.ndjson")?)?;
    let exported: BTreeSet<String> = reviews.iter().map(|row| row["id"].to_string()).collect();
    let kept: BTreeSet<String> = [proposals[0], proposals[2]]
        .iter()
        .map(|id| json!(id).to_string())
        .collect();
    assert_eq!(exported, kept, "{reviews:?}");
    assert_eq!(manifest["counts"]["ownhealth/review_item"], json!(2));
    assert!(
        !reviews.iter().any(|row| row.to_string().contains(&moving.to_string())),
        "a proposal leaked the moved document: {reviews:?}"
    );
    Ok(())
}

// An archive without the cycle history leaves out every line that names one of its ids. A document
// whose file name names one is left out whole: its entry, its file and its count.
#[tokio::test]
async fn a_document_left_out_for_a_hidden_id_leaves_its_file_and_count_out_too() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (hidden file name)").await?;
    let profile_id = family.profile("alex");
    let user = family.user("alex");
    let perm = effective_permission(&mut tx, &Principal::session(user, family.household_id), profile_id).await?;
    let source = SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        ..SrcIn::manual(Some(user))
    });
    let input: CycleEntryIn = serde_json::from_value(json!({
        "profile_id": profile_id, "date": "2026-09-01", "flow": "medium",
    }))?;
    let entry = add_cycle_entry(&mut tx, &perm, &input, &source, "person").await?;
    let pdf = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf");
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile_id), pdf)?;
    let filename = format!("synthetic {} report.pdf", entry.id);
    let mut named = NewDocument::upload(
        family.household_id,
        Some(profile_id),
        &sha,
        "application/pdf",
        pdf.len() as i64,
    );
    named.filename = Some(&filename);
    let doc = create_document(&mut tx, &named).await?;
    // the PDF is also attached to a relative
    let member_src = ownhealth_core::provenance::create_src(
        &mut tx,
        &SrcIn {
            profile_id: Some(profile_id),
            ..SrcIn::manual(Some(user))
        },
    )
    .await?;
    let member: uuid::Uuid = sqlx::query_scalar(
        "insert into family_member (profile_id, relationship, display_name, src_id, fhir) \
         values ($1, 'MTH', 'Synthetic mother', $2, \
         '{\"resourceType\": \"FamilyMemberHistory\", \"status\": \"completed\"}'::jsonb) returning id",
    )
    .bind(profile_id)
    .bind(&member_src)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("insert into family_member_document (family_member_id, document_id) values ($1, $2)")
        .bind(member)
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    let manifest = export_profile_for(
        &mut c,
        &blobs,
        profile_id,
        &mut out,
        "zip",
        ExportReach {
            cycle: false,
            cycle_cgm: false,
            ..ExportReach::FULL
        },
    )
    .await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let names: Vec<String> = zip
        .file_names()
        .map(|n| n.map(|n| n.into_owned()))
        .collect::<Result<_, _>>()?;
    let docs = if names.iter().any(|n| n == "fhir/DocumentReference.ndjson") {
        ndjson(&read(&mut zip, "fhir/DocumentReference.ndjson")?)?
    } else {
        Vec::new()
    };
    assert!(
        !names.iter().any(|n| n.starts_with(&format!("files/{sha}/"))),
        "{names:?}"
    );
    assert_eq!(manifest["counts"]["DocumentReference"], json!(docs.len()), "{manifest}");
    assert!(!manifest.to_string().contains(&entry.id.to_string()), "{manifest}");
    // the document itself is out, by its own id, and so is the relative's link to it
    let doc_id = doc.id.to_string();
    assert!(docs.iter().all(|d| d["id"] != json!(doc_id)), "{docs:?}");
    let links = if names.iter().any(|n| n == "ownhealth/family_member_document.ndjson") {
        String::from_utf8(read(&mut zip, "ownhealth/family_member_document.ndjson")?)?
    } else {
        String::new()
    };
    assert!(
        !links.contains(&doc_id),
        "a link to a file the archive left out: {links}"
    );
    assert_eq!(
        manifest["counts"]["ownhealth/family_member_document"],
        json!(0),
        "{manifest}"
    );
    Ok(())
}

#[tokio::test]
async fn profile_export_writes_doses_as_medication_administration_and_raw_rows() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};

    use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (dose export)").await?;
    let pid = family.profile("alex");
    let src = SrcRef::New(SrcIn {
        profile_id: Some(pid),
        ..SrcIn::manual(Some(family.user("alex")))
    });
    let opts = WriteOptions::new("person", true);
    let medicine = |strength: &str| {
        RecordIn::from_json(
            "medication",
            json!({
                "profile_id": pid, "kind": "medication", "name": "Synthetic ibuprofen", "strength": strength, "med_status": "active"
            }),
        )
    };
    let course = add_record(&mut tx, &medicine("400 mg")?, &src, RecordOptions::new("person"))
        .await?
        .id;
    let taken = json!({"course_id": course, "dose_state": "taken", "occurred_at": "2026-03-02T08:20:00Z",
                       "dose": "0.5", "unit": "tablet"});
    let first = log::add(
        &mut tx,
        kinds::DOSE_EVENT,
        pid,
        taken.as_object().expect("object"),
        &[],
        &src,
        &opts,
    )
    .await?;
    let fix = json!({"dose": 1});
    log::correct(
        &mut tx,
        kinds::DOSE_EVENT,
        pid,
        first.id,
        fix.as_object().expect("object"),
        None,
        &src,
        &opts,
        "whole tablet",
    )
    .await?;
    let skip = json!({"course_id": course, "dose_state": "skipped", "scheduled_at": "2026-03-02T20:00:00Z"});
    let labels = ["mental_health".to_string()];
    log::add(
        &mut tx,
        kinds::DOSE_EVENT,
        pid,
        skip.as_object().expect("object"),
        &labels,
        &src,
        &opts,
    )
    .await?;
    supersede_record(
        &mut tx,
        course,
        &medicine("600 mg")?,
        &src,
        "person",
        "changed strength",
    )
    .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    let manifest = export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    assert_eq!(manifest["counts"]["ownhealth/dose_event"], 3, "{manifest}");
    let raw = ndjson(&read(&mut zip, "ownhealth/dose_event.ndjson")?)?;
    assert_eq!(raw.len(), 3);
    assert!(raw.iter().all(|r| r["course_id"] == json!(course)));
    let fhir = ndjson(&read(&mut zip, "fhir/MedicationAdministration.ndjson")?)?;
    assert_eq!(fhir.len(), 3, "every version, tagged with its lifecycle");
    for resource in &fhir {
        assert_eq!(
            resource["supportingInformation"][0]["reference"],
            format!("MedicationStatement/{course}")
        );
    }
    let old = fhir
        .iter()
        .find(|r| r["meta"]["tag"][0]["code"] == "superseded")
        .expect("original");
    assert_eq!(old["dosage"]["dose"], json!({"value": 0.5, "unit": "tablet"}));
    let current: Vec<&Value> = fhir
        .iter()
        .filter(|r| r["meta"]["tag"][0]["code"] == "current")
        .collect();
    assert_eq!(current.len(), 2);
    let skipped = current.iter().find(|r| r["status"] == "not-done").expect("skip");
    assert_eq!(skipped["meta"]["security"][0]["code"], "mental_health");
    assert!(
        skipped["subject"]["reference"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Patient/")
    );
    let done = current.iter().find(|r| r["status"] == "completed").expect("dose");
    assert_eq!(done["dosage"]["dose"]["value"], json!(1));
    assert_eq!(done["effectiveDateTime"], "2026-03-02T08:20:00Z");
    Ok(())
}

#[tokio::test]
async fn exported_dose_references_the_issuer_course_id_and_inherits_live_labels() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let f = create_rivera_family(&mut tx, "Rivera (imported course)").await?;
    let pid = f.profile("alex");
    let src = SrcRef::New(SrcIn::manual(Some(f.user("alex"))));
    let med = RecordIn::from_json(
        "medication",
        json!({"profile_id":pid, "name":"Synthetic course",
        "fhir":{"resourceType":"MedicationStatement","id":"issuer-course","status":"active"}}),
    )?;
    let course = add_record(&mut tx, &med, &src, RecordOptions::new("import")).await?.id;
    let raw = json!({"course_id":course,"dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z"});
    log::add(
        &mut tx,
        kinds::DOSE_EVENT,
        pid,
        raw.as_object().expect("dose"),
        &[],
        &src,
        &WriteOptions::new("person", true),
    )
    .await?;
    let private = RecordIn::from_json(
        "medication",
        json!({"profile_id":pid,"name":"Synthetic course","sensitivity":["mental_health"]}),
    )?;
    supersede_record(&mut tx, course, &private, &src, "person", "label").await?;
    tx.commit().await?;
    let mut c = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let meds = ndjson(&read(&mut zip, "fhir/MedicationStatement.ndjson")?)?;
    assert!(meds.iter().any(|m| m["id"] == "issuer-course"));
    let doses = ndjson(&read(&mut zip, "fhir/MedicationAdministration.ndjson")?)?;
    assert_eq!(
        doses[0]["supportingInformation"][0]["reference"],
        "MedicationStatement/issuer-course"
    );
    assert_eq!(log::fhir_labels(&doses[0]), ["mental_health"]);
    let raw = ndjson(&read(&mut zip, "ownhealth/dose_event.ndjson")?)?;
    assert_eq!(raw[0]["course_id"], json!(course));
    assert_eq!(raw[0]["sensitivity"], json!(["mental_health"]));
    Ok(())
}

#[tokio::test]
async fn profile_export_writes_pregnancies_as_episode_of_care_for_the_patient() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (pregnancy export)").await?;
    let pid = family.profile("sam");
    let src = SrcRef::New(SrcIn {
        profile_id: Some(pid),
        ..SrcIn::manual(Some(family.user("alex")))
    });
    let opts = WriteOptions::new("person", true);
    let first = log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "start_precision": "month", "estimated_due_on": "2026-12-05"})
            .as_object()
            .expect("object"),
        &[],
        &src,
        &opts,
    )
    .await?;
    log::correct(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        pid,
        first.id,
        json!({"ended_on": "2026-11-30", "outcome": "live_birth"})
            .as_object()
            .expect("object"),
        None,
        &src,
        &opts,
        "born",
    )
    .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    let manifest = export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    assert_eq!(manifest["counts"]["ownhealth/pregnancy_episode"], 2, "{manifest}");
    let raw = ndjson(&read(&mut zip, "ownhealth/pregnancy_episode.ndjson")?)?;
    assert_eq!(raw.len(), 2);
    let fhir = ndjson(&read(&mut zip, "fhir/EpisodeOfCare.ndjson")?)?;
    assert_eq!(fhir.len(), 2, "every version, tagged with its lifecycle");
    for resource in &fhir {
        assert!(
            resource["patient"]["reference"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Patient/"),
            "{resource}"
        );
        assert!(resource.get("subject").is_none(), "{resource}");
        assert_eq!(resource["meta"]["security"][0]["code"], "reproductive");
        assert_eq!(resource["period"]["start"], "2026-03");
    }
    let current = fhir
        .iter()
        .find(|r| r["meta"]["tag"][0]["code"] == "current")
        .expect("current");
    assert_eq!(current["status"], "finished");
    assert_eq!(current["period"]["end"], "2026-11-30");
    Ok(())
}

/// Issue 517: a result left unjudged changes only the component its value came from.
#[test]
fn a_result_left_unjudged_keeps_the_flags_of_other_components() {
    let flag = |code: &str| {
        json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation",
            "code": code}]}])
    };
    let mut resource = json!({"resourceType": "Observation", "component": [
        {"valueQuantity": {"value": 13.0}, "interpretation": flag("N"), "referenceRange": [{"text": "a", "low": {"value": 12.0}}]},
        {"valueQuantity": {"value": 2.0}, "interpretation": flag("L"), "referenceRange": [{"text": "b", "low": {"value": 3.0}}]},
    ]});
    let sibling = resource["component"][1].clone();
    let part = Some("Observation/synthetic#component0");
    ownhealth_normalize::unjudge_fhir(&mut resource, None, Some("H"), part, None);
    assert_eq!(resource["component"][0]["interpretation"], flag("H"), "{resource}");
    assert!(
        resource["component"][0]["referenceRange"][0].get("low").is_none(),
        "{resource}"
    );
    assert_eq!(resource["component"][1], sibling);
    ownhealth_normalize::unjudge_fhir(&mut resource, None, None, part, None);
    assert!(resource["component"][0].get("interpretation").is_none(), "{resource}");
    assert_eq!(resource["component"][1], sibling);
}

/// Issue 517: a stored result is judged as if no pregnancy were recorded, so the export leaves the
/// FHIR form of one a recorded pregnancy covers unjudged: no flag and no bounds, with the printed
/// range kept as text. A result outside the pregnancy is exported as stored.
#[tokio::test]
async fn profile_export_leaves_a_result_a_pregnancy_covers_unjudged() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::observations::EffectiveTiming;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (pregnancy result export)").await?;
    let pid = family.profile("carmen");
    let range = "Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0";
    let mut ids = Vec::new();
    for at in ["2026-05-12T09:00:00+02:00", "2025-05-12T09:00:00+02:00"] {
        let n = ownhealth_normalize::normalize_row(
            &mut tx,
            &ownhealth_normalize::RowIn {
                profile_id: pid,
                printed_name: "Hemoglobina",
                printed_value: "11,5",
                printed_unit: Some("g/dL"),
                printed_range: Some(range),
                printed_flag: None,
                timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339(at)?),
                lang: "es",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?;
        assert_eq!(n.observation.interpretation.as_deref(), Some("L"));
        let row = commit_observation(
            &mut tx,
            &n.observation,
            &SrcRef::New(SrcIn::manual(None)),
            CommitOptions::new("person"),
        )
        .await?;
        ids.push(row.id.to_string());
    }
    // a result its source flagged, where the general range stored another flag
    let mut sent = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: "Hemoglobina",
            printed_value: "13,0",
            printed_unit: Some("g/dL"),
            printed_range: Some(range),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-06-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?
    .observation;
    sent.printed_flag = Some("H".into());
    let basis = sent.ref_basis.as_mut().expect("a lab row has a basis");
    basis.source = ownhealth_core::observations::BoundsSource::Received;
    basis.pregnancy_range_sent = true;
    assert_eq!(sent.interpretation.as_deref(), Some("N"));
    let sent = commit_observation(
        &mut tx,
        &sent,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let fhir = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    let exported = |id: &str| {
        fhir.iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("{id} is exported: {fhir:?}"))
    };
    let (covered, outside) = (exported(&ids[0]), exported(&ids[1]));
    assert!(covered.get("interpretation").is_none(), "{covered}");
    assert_eq!(covered["referenceRange"][0]["text"], range, "{covered}");
    assert!(covered["referenceRange"][0].get("low").is_none(), "{covered}");
    assert!(covered["referenceRange"][0].get("high").is_none(), "{covered}");
    assert_eq!(outside["interpretation"][0]["coding"][0]["code"], "L", "{outside}");
    let sent = exported(&sent.id.to_string());
    assert_eq!(sent["interpretation"][0]["coding"][0]["code"], "H", "{sent}");
    // picked from the ranges its source sent, one of them for pregnancy: read back, it would judge again
    assert!(sent.get("referenceRange").is_none(), "{sent}");
    assert!(outside["referenceRange"][0].get("low").is_some(), "{outside}");
    Ok(())
}

/// Issues 550, 551 and 559: a held row keeps every stored result it matches in lists that never go out under their
/// own name. The archive judges each match by who asks, as the review card does. How the date of the row was read
/// (#655) stays out too.
#[tokio::test]
async fn an_export_leaves_out_the_other_matches_of_a_held_row() -> R {
    use ownhealth_core::review::{DATE_READ_IN, HIDDEN_CHECKS, ReviewItemIn, STORED_MATCHES, create_item};
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, "Rivera (held rows)").await?;
    let pid = family.profile("alex");
    let other = json!([{"name": "conflict", "ok": false, "reason": "conflict",
                        "detail": "another document holds 123.45 for this date"}]);
    for (kind, payload) in [
        (
            "candidate_row",
            json!({"observation": {}, "checks": [], "stored_matches": other, "date_read_in": "day_first"}),
        ),
        (
            "agent_proposal",
            json!({"rows": [{"printed_name": "Synthetic", "checks": [], "hidden_checks": other}]}),
        ),
    ] {
        let item = ReviewItemIn {
            household_id: Some(family.household_id),
            profile_id: Some(pid),
            kind: kind.into(),
            payload,
            ..ReviewItemIn::default()
        };
        create_item(&mut c, &item).await?;
    }
    let no_labs = ExportReach {
        sensitive_labs: false,
        ..ExportReach::FULL
    };
    for (reach, told) in [(ExportReach::FULL, true), (no_labs, false)] {
        let mut out = Cursor::new(Vec::new());
        export_profile_for(&mut c, &blobs, pid, &mut out, "zip", reach).await?;
        let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
        let items = ndjson(&read(&mut zip, "ownhealth/review_item.ndjson")?)?;
        assert_eq!(items.len(), 2, "{items:?}");
        let items = json!(items).to_string();
        assert!(
            !items.contains(HIDDEN_CHECKS) && !items.contains(STORED_MATCHES),
            "{items}"
        );
        assert!(!items.contains(DATE_READ_IN), "{items}");
        assert_eq!(items.contains("123.45"), told, "{items}");
        assert!(items.contains("Synthetic"), "{items}");
    }
    Ok(())
}

/// A guardian without read:sensitive exports a result a pregnancy could change unassessed, whether or
/// not one is recorded: its FHIR form does not tell the two apart.
#[tokio::test]
async fn an_export_without_read_sensitive_tells_no_pregnancy_apart() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::observations::EffectiveTiming;
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (guardian export)").await?;
    let (pid, alex) = (family.profile("carmen"), family.user("alex"));
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(alex)
        .bind(pid)
        .bind(&["read:summary", "read:labs"][..])
        .execute(&mut *tx)
        .await?;
    let range = "Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0";
    let mut n = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: "Hemoglobina",
            printed_value: "11,5",
            printed_unit: Some("g/dL"),
            printed_range: Some(range),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    assert_eq!(n.observation.interpretation.as_deref(), Some("L"));
    // its source sent a flag of its own, which no reader without read:sensitive is shown either
    n.observation.printed_flag = Some("H".into());
    n.observation.ref_basis.as_mut().expect("a lab row has a basis").source =
        ownhealth_core::observations::BoundsSource::Received;
    commit_observation(
        &mut tx,
        &n.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    let perm = effective_permission(&mut tx, &Principal::session(alex, family.household_id), pid).await?;
    tx.commit().await?;
    let exported = async |reach: ExportReach| -> anyhow::Result<Value> {
        let mut out = Cursor::new(Vec::new());
        let mut c = db.pool.acquire().await?;
        export_profile_for(&mut c, &blobs, pid, &mut out, "zip", reach).await?;
        let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
        let rows = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
        Ok(rows
            .into_iter()
            .find(|r| r["referenceRange"][0]["text"] == range)
            .expect("the result is exported"))
    };
    let guardian = ExportReach::of(&perm);
    let before = exported(guardian).await?;
    let full = exported(ExportReach::FULL).await?;
    assert_eq!(full["interpretation"][0]["coding"][0]["code"], "L", "{full}");
    let mut c = db.pool.acquire().await?;
    log::add(
        &mut c,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    drop(c);
    let covered = exported(ExportReach::FULL).await?;
    assert_eq!(covered["interpretation"][0]["coding"][0]["code"], "H", "{covered}");
    assert_eq!(
        exported(guardian).await?,
        before,
        "the archive tells the pregnancy apart"
    );
    assert!(before.get("interpretation").is_none(), "{before}");
    assert!(before["referenceRange"][0].get("low").is_none(), "{before}");
    Ok(())
}

/// A daily CSV the export may not carry (sensitive, for a caller without `read:sensitive`) leaves out
/// its citations everywhere: the raw `src` rows and the FHIR Provenance too.
#[tokio::test]
async fn a_withheld_daily_csv_leaves_no_provenance() -> R {
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::derived_wearables as dw;
    use ownhealth_ops::export::export_profile_with_wearables;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (daily export)").await?;
    let pid = f.profile("alex");
    let csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-03-29,steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,true\n",
    );
    let mut tx = db.pool.begin().await?;
    let perm = lock_own_permission(&mut tx, &Principal::session(f.user("alex"), f.household_id), pid).await?;
    let preview = dw::parse(csv.as_bytes())?;
    let id = dw::save(&mut tx, &perm, "synthetic-steps.csv", csv.as_bytes(), &preview).await?;
    let src: String = sqlx::query_scalar("select src_id from wearable_derived_day where derivation_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    let cites = |access| {
        let (blobs, pool, src) = (&blobs, &db.pool, src.clone());
        async move {
            let mut conn = pool.acquire().await?;
            let mut out = Cursor::new(Vec::new());
            export_profile_with_wearables(&mut conn, blobs, pid, &mut out, "zip", access).await?;
            let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
            let provenance = ndjson(&read(&mut z, "fhir/Provenance.ndjson")?)?;
            let raw = match read(&mut z, "ownhealth/src.ndjson") {
                Ok(bytes) => ndjson(&bytes)?,
                Err(_) => Vec::new(),
            };
            let named = |rows: &[Value]| rows.iter().any(|row| row.to_string().contains(&src));
            Ok::<_, anyhow::Error>((named(&provenance), named(&raw)))
        }
    };
    assert_eq!(
        cites((true, true)).await?,
        (true, true),
        "the export carries a readable CSV's citations"
    );
    assert_eq!(
        cites((true, false)).await?,
        (false, false),
        "a withheld CSV's citations were exported"
    );
    Ok(())
}

#[tokio::test]
async fn cr7_observation_link_skips_unexported_documents_and_counts_written_only() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{CYCLE_DOC_TYPE, NewDocument, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (obs link export)").await?;
    let pid = family.profile("alex");
    let hh = family.household_id;

    let visible_bytes = b"visible lab pdf";
    let visible_sha = blobs.put_bytes(BlobOwner::Profile(pid), visible_bytes)?;
    let visible_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("lab.pdf"),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(
                hh,
                Some(pid),
                &visible_sha,
                "application/pdf",
                visible_bytes.len() as i64,
            )
        },
    )
    .await?;

    let cycle_bytes = b"date,flow\n2026-08-01,light\n";
    let cycle_sha = blobs.put_bytes(BlobOwner::Profile(pid), cycle_bytes)?;
    let cycle_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cycle.csv"),
            doc_type: Some(CYCLE_DOC_TYPE),
            ..NewDocument::upload(hh, Some(pid), &cycle_sha, "text/csv", cycle_bytes.len() as i64)
        },
    )
    .await?;

    let vis_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            document_id: Some(visible_doc.id),
            ..SrcIn::manual(Some(family.user("alex")))
        }),
        Some(pid),
    )
    .await?;
    let hid_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            document_id: Some(cycle_doc.id),
            ..SrcIn::manual(Some(family.user("alex")))
        }),
        Some(pid),
    )
    .await?;
    let committed = commit_observation(
        &mut tx,
        &obs(pid, "100", "2026-10-01")?,
        &SrcRef::Id(vis_src.clone()),
        CommitOptions::new("person"),
    )
    .await?;
    let obs_id = committed.id;
    sqlx::query(
        "insert into observation_link (observation_id, src_id, document_id) \
         values ($1, $2, $3), ($1, $4, $5)",
    )
    .bind(obs_id)
    .bind(&vis_src)
    .bind(visible_doc.id)
    .bind(&hid_src)
    .bind(cycle_doc.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Without cycle reach, cycle_doc is not exported: the link referencing it must be omitted
    // and not counted in manifest["counts"]["ownhealth/observation_link"].
    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    assert_eq!(manifest["counts"]["ownhealth/observation_link"], 1, "{manifest}");
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let links = ndjson(&read(&mut z, "ownhealth/observation_link.ndjson")?)?;
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0]["document_id"], json!(visible_doc.id));
    assert!(!links[0].to_string().contains(&cycle_doc.id.to_string()));
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_hides_cgm_backed_cycle_records_and_provenance() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = effective_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    // Ordinary manual cycle day (must stay in export when cycle=true, cycle_cgm=false).
    let ordinary = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 10).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    // CGM-backed cycle document and cycle period (must be omitted when cycle_cgm=false).
    let cgm_bytes = b"record,start,end\nperiod,2026-08-01,2026-08-05\n";
    let cgm_sha = blobs.put_bytes(BlobOwner::Profile(pid), cgm_bytes)?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-cycle.csv"),
            doc_type: Some(ownhealth_core::documents::WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                family.household_id,
                Some(pid),
                &cgm_sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            document_id: Some(cgm_doc.id),
            ..SrcIn::manual(Some(family.user("alex")))
        }),
        Some(pid),
    )
    .await?;
    tx.commit().await?;

    let mut tx = db.pool.begin().await?;
    let cgm_period = ownhealth_core::cycle_history::add_interval(
        &mut tx,
        &perm,
        &ownhealth_core::cycle_history::CycleIntervalIn {
            profile_id: pid,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 1).context("date")?,
            end_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 5),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("reported".into()),
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    // CGM-backed cycle entry plus a manual correction superseding it: both must hide when cycle_cgm=false.
    let cgm_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 2).context("date")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    let corrected_cgm_entry = ownhealth_core::private_records::correct_cycle_entry(
        &mut tx,
        &perm,
        cgm_entry.id,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 2).context("date")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        None,
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
        "correction of CGM-backed day",
    )
    .await?;
    tx.commit().await?;

    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: true,
        cycle_cgm: false,
        wearables: (false, false),
        ..ExportReach::FULL
    };
    let _manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let entries_txt = String::from_utf8(read(&mut z, "ownhealth/cycle_entry.ndjson")?)?;
    let intervals_txt = read_optional_utf8(&mut z, "ownhealth/cycle_interval.ndjson")?;
    let prov_txt = read_optional_utf8(&mut z, "fhir/Provenance.ndjson")?;
    assert!(
        entries_txt.contains(&ordinary.id.to_string()),
        "ordinary cycle entry missing"
    );
    assert!(
        !entries_txt.contains(&cgm_entry.id.to_string()),
        "superseded CGM-backed cycle entry leaked into ZIP export: {entries_txt}"
    );
    assert!(
        !entries_txt.contains(&corrected_cgm_entry.id.to_string()),
        "corrected CGM-backed cycle entry leaked into ZIP export: {entries_txt}"
    );
    assert!(
        !intervals_txt.contains(&cgm_period.id.to_string()),
        "CGM-backed cycle period leaked into ZIP export: {intervals_txt}"
    );
    assert!(
        !prov_txt.contains(&cgm_src.replace('_', "-")),
        "CGM-backed cycle provenance leaked into ZIP export: {prov_txt}"
    );

    // Positive control: flip only cycle_cgm=true (keeping wearables=(false, false)) to isolate
    // cycle_cgm as the switch; the CGM-backed records and provenance must appear.
    let mut out_full = Cursor::new(Vec::new());
    let reach_full = ExportReach {
        cycle: true,
        cycle_cgm: true,
        wearables: (false, false),
        ..ExportReach::FULL
    };
    let _manifest_full = export_profile_for(&mut conn, &blobs, pid, &mut out_full, "zip", reach_full).await?;
    let mut z_full = zip::ZipArchive::new(Cursor::new(out_full.into_inner()))?;
    let full_entries = String::from_utf8(read(&mut z_full, "ownhealth/cycle_entry.ndjson")?)?;
    let full_intervals = String::from_utf8(read(&mut z_full, "ownhealth/cycle_interval.ndjson")?)?;
    let full_prov = String::from_utf8(read(&mut z_full, "fhir/Provenance.ndjson")?)?;
    assert!(
        full_entries.contains(&cgm_entry.id.to_string()),
        "positive control: superseded CGM-backed entry missing when cycle_cgm=true: {full_entries}"
    );
    assert!(
        full_entries.contains(&corrected_cgm_entry.id.to_string()),
        "positive control: corrected CGM-backed entry missing when cycle_cgm=true: {full_entries}"
    );
    assert!(
        full_intervals.contains(&cgm_period.id.to_string()),
        "positive control: CGM-backed cycle period missing when cycle_cgm=true: {full_intervals}"
    );
    assert!(
        full_prov.contains(&cgm_src.replace('_', "-")),
        "positive control: CGM-backed cycle provenance missing when cycle_cgm=true: {full_prov}"
    );
    Ok(())
}

#[tokio::test]
async fn option_a_zip_export_keeps_ordinary_cgm_document_without_wearables_scope() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");

    let bytes = b"date,glucose\n2026-08-03,108\n";
    let sha = blobs.put_bytes(BlobOwner::Profile(pid), bytes)?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("ordinary-cgm.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(family.household_id, Some(pid), &sha, "text/csv", bytes.len() as i64)
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = jsonb_set(coalesce(flags, '{}'::jsonb), '{cgm_csv}', 'true'::jsonb) where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Exporter lacks `read:wearables` (`cycle_cgm: false`, `wearables: (false, false)`):
    // ordinary CGM documents must still be included in the profile ZIP archive, matching d30a8392.
    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: true,
        cycle_cgm: false,
        wearables: (false, false),
        ..ExportReach::FULL
    };
    let _manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let doc_refs = read_optional_utf8(&mut z, "fhir/DocumentReference.ndjson")?;
    assert!(
        doc_refs.contains(&cgm_doc.id.to_string()),
        "ordinary CGM document must remain in ZIP export when exporter lacks read:wearables: {doc_refs}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_omits_daily_observations_for_redacted_daily_doc() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::derived_wearables as dw;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    // Hidden cycle entry whose UUID appears in a daily CSV's filename.
    let cycle_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 10).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    let csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-08-10,steps,sum,5000,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,18,false\n",
    );
    let filename = format!("daily {} export.csv", cycle_entry.id);
    let preview = dw::parse(csv.as_bytes())?;
    let derivation_id = dw::save(&mut tx, &perm, &filename, csv.as_bytes(), &preview).await?;
    let daily_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(derivation_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    // Without cycle reach, daily_doc's DocumentReference is redacted by its filename containing
    // cycle_entry.id; daily observations must not emit dangling derivedFrom references to it.
    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let _manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let doc_refs = read_optional_utf8(&mut z, "fhir/DocumentReference.ndjson")?;
    assert!(!doc_refs.contains(&daily_doc_id.to_string()));
    let obs_txt = read_optional_utf8(&mut z, "fhir/Observation.ndjson")?;
    assert!(
        !obs_txt.contains(&format!("DocumentReference/{daily_doc_id}")),
        "daily observation referenced omitted DocumentReference: {obs_txt}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_omits_daily_observations_for_hidden_cycle_source_id() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::derived_wearables as dw;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    let cycle_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 12).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    // Daily CSV whose source_id is the hidden cycle entry UUID (ordinary filename).
    let csv = format!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n\
         2026-08-12,steps,sum,4200,count,{},apple_health,step-sum,1,null,Europe/Madrid,day,0.5,18,false\n",
        cycle_entry.id
    );
    let preview = dw::parse(csv.as_bytes())?;
    dw::save(&mut tx, &perm, "daily-export.csv", csv.as_bytes(), &preview).await?;
    tx.commit().await?;

    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let counts = manifest["counts"].as_object().context("counts")?;
    for key in [
        "ownhealth/wearable_derivation",
        "Device",
        "ownhealth/wearable_derived_day",
        "Observation",
    ] {
        assert_eq!(
            counts.get(key).and_then(Value::as_u64).unwrap_or(0),
            0,
            "rejected daily parent must not increment {key} count: {manifest}"
        );
    }
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let devices_txt = read_optional_utf8(&mut z, "fhir/Device.ndjson")?;
    let obs_txt = read_optional_utf8(&mut z, "fhir/Observation.ndjson")?;
    assert!(
        !devices_txt.contains(&cycle_entry.id.to_string()),
        "hidden cycle UUID leaked into Device.ndjson: {devices_txt}"
    );
    assert!(
        !obs_txt.contains("Device/wearable-source-"),
        "daily Observation emitted referencing omitted Device: {obs_txt}"
    );
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_omits_daily_csv_blob_and_doc_ref_for_hidden_cycle_source_id() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::derived_wearables as dw;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    let cycle_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 16).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    // 1. Daily CSV whose `source_id` names the hidden cycle record (ordinary filename).
    let hidden_csv = format!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n\
         2026-08-16,steps,sum,4200,count,{},apple_health,step-sum,1,null,Europe/Madrid,day,0.5,18,false\n",
        cycle_entry.id
    );
    let hidden_sha = blobs.put_bytes(BlobOwner::Profile(pid), hidden_csv.as_bytes())?;
    let hidden_preview = dw::parse(hidden_csv.as_bytes())?;
    let hidden_derivation = dw::save(
        &mut tx,
        &perm,
        "hidden-source-daily.csv",
        hidden_csv.as_bytes(),
        &hidden_preview,
    )
    .await?;
    let hidden_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(hidden_derivation)
        .fetch_one(&mut *tx)
        .await?;

    // 2. Daily CSV whose `source_id` is ordinary (must stay in the archive).
    let visible_csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-08-16,steps,sum,6100,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,18,false\n",
    );
    let visible_sha = blobs.put_bytes(BlobOwner::Profile(pid), visible_csv.as_bytes())?;
    let visible_preview = dw::parse(visible_csv.as_bytes())?;
    let visible_derivation = dw::save(
        &mut tx,
        &perm,
        "visible-source-daily.csv",
        visible_csv.as_bytes(),
        &visible_preview,
    )
    .await?;
    let visible_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(visible_derivation)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    // Export with wearables access but NO cycle access.
    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let _manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;

    let doc_refs = read_optional_utf8(&mut z, "fhir/DocumentReference.ndjson")?;
    assert!(
        !doc_refs.contains(&hidden_doc_id.to_string()),
        "daily CSV with hidden cycle source_id must not emit a DocumentReference: {doc_refs}"
    );
    assert!(
        doc_refs.contains(&visible_doc_id.to_string()),
        "daily CSV with visible source_id must keep its DocumentReference: {doc_refs}"
    );

    let hidden_member = format!("files/{hidden_sha}/hidden-source-daily.csv");
    let visible_member = format!("files/{visible_sha}/visible-source-daily.csv");
    assert!(
        z.by_name(&hidden_member).is_err(),
        "daily CSV blob whose source_id names a hidden cycle record must not be copied into the ZIP"
    );
    let visible_bytes = read(&mut z, &visible_member)?;
    assert_eq!(visible_bytes, visible_csv.as_bytes());
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_omits_daily_csv_for_hidden_cycle_in_method_key_or_version() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::derived_wearables as dw;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    let cycle_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 17).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    // 1. Hidden cycle UUID in `method_key`.
    let key_csv = format!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n\
         2026-08-17,steps,sum,4100,count,Sample phone,apple_health,{},1,null,Europe/Madrid,day,0.5,18,false\n",
        cycle_entry.id
    );
    let key_sha = blobs.put_bytes(BlobOwner::Profile(pid), key_csv.as_bytes())?;
    let key_preview = dw::parse(key_csv.as_bytes())?;
    let key_deriv = dw::save(
        &mut tx,
        &perm,
        "hidden-method-key.csv",
        key_csv.as_bytes(),
        &key_preview,
    )
    .await?;
    let key_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(key_deriv)
        .fetch_one(&mut *tx)
        .await?;

    // 2. Hidden cycle UUID in `method_version`.
    let ver_csv = format!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n\
         2026-08-17,steps,sum,4300,count,Sample phone,apple_health,step-sum,{},null,Europe/Madrid,day,0.5,18,false\n",
        cycle_entry.id
    );
    let ver_sha = blobs.put_bytes(BlobOwner::Profile(pid), ver_csv.as_bytes())?;
    let ver_preview = dw::parse(ver_csv.as_bytes())?;
    let ver_deriv = dw::save(
        &mut tx,
        &perm,
        "hidden-method-ver.csv",
        ver_csv.as_bytes(),
        &ver_preview,
    )
    .await?;
    let ver_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(ver_deriv)
        .fetch_one(&mut *tx)
        .await?;

    // 3. Ordinary daily CSV (visible control).
    let visible_csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-08-17,steps,sum,6200,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,18,false\n",
    );
    let visible_sha = blobs.put_bytes(BlobOwner::Profile(pid), visible_csv.as_bytes())?;
    let visible_preview = dw::parse(visible_csv.as_bytes())?;
    let visible_deriv = dw::save(
        &mut tx,
        &perm,
        "visible-method.csv",
        visible_csv.as_bytes(),
        &visible_preview,
    )
    .await?;
    let visible_doc_id: Uuid = sqlx::query_scalar("select document_id from wearable_derivation where id = $1")
        .bind(visible_deriv)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let _manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;

    let doc_refs = read_optional_utf8(&mut z, "fhir/DocumentReference.ndjson")?;
    assert!(
        !doc_refs.contains(&key_doc_id.to_string()),
        "daily CSV with hidden cycle UUID in method_key must not emit a DocumentReference: {doc_refs}"
    );
    assert!(
        !doc_refs.contains(&ver_doc_id.to_string()),
        "daily CSV with hidden cycle UUID in method_version must not emit a DocumentReference: {doc_refs}"
    );
    assert!(
        doc_refs.contains(&visible_doc_id.to_string()),
        "ordinary daily CSV must keep its DocumentReference: {doc_refs}"
    );

    assert!(
        z.by_name(&format!("files/{key_sha}/hidden-method-key.csv")).is_err(),
        "daily CSV blob with hidden cycle UUID in method_key must not be copied into the ZIP"
    );
    assert!(
        z.by_name(&format!("files/{ver_sha}/hidden-method-ver.csv")).is_err(),
        "daily CSV blob with hidden cycle UUID in method_version must not be copied into the ZIP"
    );
    assert_eq!(
        read(&mut z, &format!("files/{visible_sha}/visible-method.csv"))?,
        visible_csv.as_bytes()
    );
    Ok(())
}

#[tokio::test]
async fn cr_zip_export_redacts_hidden_cycle_id_in_profile_display_name() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, lock_own_permission};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ops::export::{ExportReach, export_profile_for};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path().join("blobs"))?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera").await?;
    let pid = family.profile("alex");
    let perm = lock_own_permission(
        &mut tx,
        &Principal::session(family.user("alex"), family.household_id),
        pid,
    )
    .await?;

    let cycle_entry = ownhealth_core::private_records::add_cycle_entry(
        &mut tx,
        &perm,
        &ownhealth_core::private_records::CycleEntryIn {
            profile_id: pid,
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 20).context("date")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(Some(family.user("alex")))),
        "person",
    )
    .await?;

    sqlx::query("update profile set display_name = $2 where id = $1")
        .bind(pid)
        .bind(format!("Alex {}", cycle_entry.id))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut conn = db.pool.acquire().await?;
    let mut out = Cursor::new(Vec::new());
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        wearables: (true, true),
        ..ExportReach::FULL
    };
    let manifest = export_profile_for(&mut conn, &blobs, pid, &mut out, "zip", reach).await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;

    let patient_txt = read_optional_utf8(&mut z, "fhir/Patient.ndjson")?;
    assert!(
        patient_txt.contains(&pid.to_string()),
        "Patient resource must not be dropped when display_name contains a hidden cycle id: {patient_txt}"
    );
    assert!(
        !patient_txt.contains(&cycle_entry.id.to_string()),
        "hidden cycle id must be redacted from Patient resource: {patient_txt}"
    );
    assert!(
        patient_txt.contains("[redacted]"),
        "Patient display_name must be redacted: {patient_txt}"
    );
    assert_eq!(
        manifest["profile"]["display_name"],
        json!("[redacted]"),
        "manifest must use the same redacted display_name: {manifest}"
    );
    Ok(())
}

/// Issue 517: an archive read back into another profile judges no result a pregnancy covered. One whose
/// source sent a range for pregnancy beside the general one comes back with no range and no flag. One
/// whose range text names a band for pregnancy keeps that text, so the band is read again.
#[tokio::test]
async fn an_unjudged_result_read_back_from_an_export_stays_unjudged_or_reads_its_pregnancy_band() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::observations::EffectiveTiming;

    const GLUCOSE: &str = "2345-7";
    /// Import `lines` as one NDJSON file for Carmen and accept what it holds for review.
    async fn read_in(c: &mut PgConnection, blobs: &BlobStore, f: &Family, lines: &[Value]) -> R {
        let data = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
        let pid = f.profile("carmen");
        ownhealth_core::family::shared::lock_history(c, f.household_id).await?;
        let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(pid), data.as_bytes())?;
        let doc = create_document(
            c,
            &NewDocument {
                filename: Some("synthetic.ndjson"),
                ..NewDocument::upload(
                    f.household_id,
                    Some(pid),
                    &sha,
                    "application/fhir+ndjson",
                    data.len() as i64,
                )
            },
        )
        .await?;
        let summary = ownhealth_ingest_structured::fhir::import_fhir(c, blobs, doc.id).await?;
        let held: Vec<Uuid> =
            sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
                .bind(doc.id)
                .fetch_all(&mut *c)
                .await?;
        println!("import: {summary:?}, held: {}", held.len());
        for item in held {
            review::accept(c, item, f.user("alex"), None).await?;
        }
        Ok(())
    }
    #[derive(Debug, sqlx::FromRow)]
    struct Stored {
        interpretation: Option<String>,
        ref_low: Option<f64>,
        ref_high: Option<f64>,
        printed_ref_range: Option<String>,
        ref_basis: Option<Value>,
    }
    async fn stored(c: &mut PgConnection, pid: Uuid, glucose: bool) -> anyhow::Result<Stored> {
        Ok(sqlx::query_as(
            "select interpretation, ref_low::float8, ref_high::float8, printed_ref_range, ref_basis \
             from observation where profile_id = $1 and status = 'current' \
             and (loinc is not distinct from $2) = $3",
        )
        .bind(pid)
        .bind(GLUCOSE)
        .bind(glucose)
        .fetch_one(c)
        .await?)
    }

    ownhealth_ingest_structured::register();
    let (db, dir) = (TestDb::new().await?, tempfile::tempdir()?);
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (read back, source)").await?;
    let pid = family.profile("carmen");
    let mgdl = |v: f64| json!({"value": v, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let applies = |code: &str| json!([{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]);
    let patient = json!({"resourceType": "Patient", "id": "synthetic-carmen", "name": [{"text": "Carmen Ortega"}],
        "birthDate": "1955-01-30"});
    let glucose = json!({"resourceType": "Observation", "id": "synthetic-read-back", "status": "final",
    "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
        "code": "laboratory"}]}],
    "code": {"coding": [{"system": "http://loinc.org", "code": GLUCOSE}]},
    "subject": {"reference": "Patient/synthetic-carmen"},
    "effectiveDateTime": "2026-05-12T09:00:00+02:00", "valueQuantity": mgdl(105.0),
    "referenceRange": [
        {"low": mgdl(70.0), "high": mgdl(100.0), "appliesTo": applies("248152002")},
        {"high": mgdl(92.0), "appliesTo": applies("77386006")},
    ]});
    read_in(&mut tx, &blobs, &family, &[patient, glucose]).await?;
    let first = stored(&mut tx, pid, true).await?;
    assert_eq!(first.interpretation.as_deref(), Some("H"), "{first:?}");
    let basis = first.ref_basis.as_ref().expect("a lab row has a basis");
    assert_eq!(basis["pregnancy_range_sent"], true, "{first:?}");

    let range = "Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0";
    let printed = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: "Hemoglobina",
            printed_value: "11,5",
            printed_unit: Some("g/dL"),
            printed_range: Some(range),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    assert_eq!(printed.observation.interpretation.as_deref(), Some("L"));
    commit_observation(
        &mut tx,
        &printed.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    // what a queued re-derivation of the profile would store before the export
    let changed = ownhealth_normalize::rederive(&mut tx, Some(pid), None).await?;
    println!("rows the pregnancy changed before the export: {changed}");
    tx.commit().await?;

    let mut out = Cursor::new(Vec::new());
    let mut c = db.pool.acquire().await?;
    export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let mut lines = ndjson(&read(&mut zip, "fhir/Patient.ndjson")?)?;
    let results = ndjson(&read(&mut zip, "fhir/Observation.ndjson")?)?;
    lines.extend(results);
    for line in &lines {
        println!("exported: {line}");
    }

    // read back where no pregnancy is recorded, so nothing but the archive can leave a result unjudged
    let (db, dir) = (TestDb::new().await?, tempfile::tempdir()?);
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (read back, target)").await?;
    let pid = family.profile("carmen");
    read_in(&mut tx, &blobs, &family, &lines).await?;
    let (sent, banded) = (stored(&mut tx, pid, true).await?, stored(&mut tx, pid, false).await?);
    println!("read back: {sent:?}\nread back: {banded:?}");
    let could_judge = |row: &Stored| -> anyhow::Result<bool> {
        let basis = row.ref_basis.clone().map(serde_json::from_value).transpose()?;
        Ok(ownhealth_normalize::pregnancy_band_could_judge(
            row.printed_ref_range.as_deref(),
            basis.as_ref(),
            Some("female"),
        ))
    };
    assert_eq!(banded.printed_ref_range.as_deref(), Some(range), "{banded:?}");
    assert!(
        could_judge(&banded)?,
        "the pregnancy band is not read again: {banded:?}"
    );
    assert_eq!(sent.interpretation, None, "the general range judged it: {sent:?}");
    assert_eq!((sent.ref_low, sent.ref_high), (None, None), "{sent:?}");
    Ok(())
}
