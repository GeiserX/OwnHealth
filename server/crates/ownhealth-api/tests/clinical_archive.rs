mod lane_i;

use std::collections::BTreeSet;

use anyhow::Context;
use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app, glucose_pdf};
use ownhealth_core::observations::{CommitOptions, EffectivePrecision, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Value, json};
use uuid::Uuid;

fn sha256_hex(bytes: &[u8]) -> Result<String, std::fmt::Error> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

fn lab_observation(app: &App, value: &str) -> anyhow::Result<ObservationIn> {
    Ok(ObservationIn::from_json(json!({
        "profile_id": app.family.profile("alex"),
        "source_kind": "self_reported", "printed_name": "Glucosa",
        "printed_value": value, "value_num": value, "printed_unit": "mg/dL", "unit_ucum": "mg/dL",
        "derivation_version": "test", "alias_group": "glucose",
        "effective_at": "2026-09-14T00:00:00Z",
    }))?)
}

async fn saved_lab(app: &App, value: &str) -> anyhow::Result<Uuid> {
    store_lab(app, &lab_observation(app, value)?, EffectivePrecision::Date).await
}

async fn store_lab(app: &App, obs: &ObservationIn, precision: EffectivePrecision) -> anyhow::Result<Uuid> {
    let mut tx = app.rt.pool.begin().await?;
    let result = commit_observation(
        &mut tx,
        obs,
        &SrcRef::New(SrcIn::manual(Some(app.family.user("alex")))),
        CommitOptions {
            effective_precision: precision,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    tx.commit().await?;
    Ok(result.id)
}

async fn original(app: &App) -> anyhow::Result<(Value, Vec<u8>)> {
    let pdf = glucose_pdf("LN-ARCHIVE");
    let (status, uploaded) = app
        .upload(
            "alex",
            &[("profile", "alex"), ("archive", "true")],
            &[("informe.pdf", &pdf)],
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let item = uploaded["items"][0].clone();
    let id = serde_json::from_value(item["document_id"].clone())?;
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &app.rt.blobs, id, false).await?;
    tx.commit().await?;
    Ok((item, pdf))
}

fn lab_row(source_sha: &Value, value: &str) -> Value {
    json!({
        "source": {"sha256": source_sha, "page": 1},
        "kind": "observation",
        "lab": {"alias_group":"glucose", "date":"2026-09-14", "name":"Glucosa", "value":value, "unit":"mg/dL"}
    })
}

#[tokio::test]
async fn pdf_dry_run_and_approval_corroborate_a_date_only_manual_fact() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92").await?;
    let (original, _) = original(&app).await?;
    let doc = original["document_id"].as_str().unwrap_or_default();
    let path = format!("/documents/{doc}/archive");
    let (status, preview) = app.get("alex", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(preview["rows"][0]["page"], 1);
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target));
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1})),
    );
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    let (_, detail) = app.get("alex", &format!("/documents/{doc}/facts")).await?;
    assert_eq!(detail["facts"][0]["label"], "Glucosa", "{detail}");
    assert_eq!(detail["facts"][0]["page"], 1);
    let audited: Option<Vec<String>> =
        sqlx::query_scalar("select src_ids from audit_event where action = 'archive_approve'")
            .fetch_one(&app.rt.pool)
            .await?;
    assert_eq!(json!(audited), json!([detail["facts"][0]["src_id"]]));
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"], json!([]));
    Ok(())
}

/// The cookie can be of another account than the one the page shows, after a sign-in in another tab. No approval of that
/// page is stored in the other name, whatever its preview says, and a page that lost its account is refused the same way.
#[tokio::test]
async fn an_approval_from_the_page_of_another_account_stores_nothing() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (original, _) = original(&app).await?;
    let doc = original["document_id"].as_str().unwrap_or_default();
    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["outcome"], "exact", "{preview}");
    let (batch, stale) = (json!({"version": preview["version"]}), json!({"version": "stale"}));
    let one = json!({"version": preview["version"], "key": row["key"], "target": row["matches"][0]["id"]});
    let named = |body: &Value, shown: &Value| {
        let mut body = body.clone();
        body["as"] = shown.clone();
        Some(body)
    };
    let stored = "select count(*) from audit_event where action = 'archive_approve'";
    let other = json!(app.family.user("carmen"));
    for body in [&batch, &one, &stale] {
        for shown in [&other, &Value::Null, &json!(""), &json!("alex"), &json!(7), &json!([])] {
            let (status, answer) = app.post("alex", &path, named(body, shown)).await?;
            assert_eq!(
                (status, &answer["detail"]["code"]),
                (StatusCode::CONFLICT, &json!("another_account")),
                "{body} {shown}: {answer}"
            );
        }
    }
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    assert_eq!(app.count(stored).await?, 0);
    // who may not review the document gets one answer, with an account and without
    let grant = "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'viewer', array['read:records', 'read:labs'])
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories";
    sqlx::query(grant)
        .bind(app.family.profile("alex"))
        .bind(app.family.user("sam"))
        .execute(&app.rt.pool)
        .await?;
    let none = app.post("sam", &path, Some(batch.clone())).await?;
    assert_eq!(none.0, StatusCode::NOT_FOUND, "{}", none.1);
    assert_eq!(app.post("sam", &path, named(&batch, &other)).await?, none);
    // the page of the caller stores it
    let mine = json!(app.family.user("alex"));
    assert_eq!(
        app.post("alex", &path, named(&batch, &mine)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count(stored).await?, 1);
    Ok(())
}

/// An archive row that cites a result typed by hand did not give it its value: the result is not called corrected
/// because the report prints the number another way.
#[tokio::test]
async fn an_archive_row_that_cites_a_result_is_not_what_was_read() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92.0").await?;
    let (original, _) = original(&app).await?;
    let doc = original["document_id"].as_str().unwrap_or_default();
    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    let approval = Some(json!({"version":preview["version"]}));
    assert_eq!(
        app.post("alex", &path, approval).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let cited: Vec<Uuid> = sqlx::query_scalar(
        "select unnest(result_ids) from review_item where status = 'accepted' and kind = 'candidate_row' \
         and payload->'observation'->>'printed_value' = '92'",
    )
    .fetch_all(&app.rt.pool)
    .await?;
    assert_eq!(cited, [target]);
    let mut c = app.conn().await?;
    let now = ownhealth_core::review::stored_now(&mut c, target, true).await?;
    let now = now.context("the result")?;
    assert_eq!((now.value.printed_value.as_str(), now.corrected), ("92.0", false));
    Ok(())
}

#[tokio::test]
async fn jsonl_explains_every_row_and_preserves_originals_and_existing_versions() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (original, pdf) = original(&app).await?;
    let uid = app.family.user("alex");
    let pid = app.family.profile("alex");
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    let condition = RecordIn::from_json(
        "condition",
        json!({
            "profile_id": pid, "text": "Insomnio", "onset": "2026-09-14", "sensitivity": ["mental_health"],
        }),
    )?;
    let mut tx = app.rt.pool.begin().await?;
    let existing = add_record(
        &mut tx,
        &condition,
        &SrcRef::New(SrcIn::manual(Some(uid))),
        RecordOptions::new("person"),
    )
    .await?
    .id;
    tx.commit().await?;

    let original_sha = &original["sha256"];
    let exact = lab_row(original_sha, "92,0");
    let conflict = lab_row(original_sha, "103");
    let mut unmatched = exact.clone();
    unmatched["lab"]["date"] = json!("2026-09-15");
    let record = json!({
        "kind":"condition", "source":{"sha256": original_sha, "page":1}, "record_id":existing,
        "fields":{"text":"Insomnio", "onset":"2026-09-14"}
    });
    let mut unavailable = exact.clone();
    unavailable["source"]["page"] = json!(2);
    let sidecar = format!(
        "{}\n{}\n{}\n{}\ninvalid JSON stays in the original\n{}\n{}\n",
        json!({"schema":"ownhealth.clinical-archive/v1"}),
        exact,
        conflict,
        unmatched,
        record,
        unavailable,
    );
    let fields = [("profile", "alex"), ("archive", "true")];
    let files = [("manifest.jsonl", sidecar.as_bytes())];
    let upload = || app.upload("alex", &fields, &files);
    let (status, upload_result) = upload().await?;
    assert_eq!(status, StatusCode::OK, "{upload_result}");
    let manifest = upload_result["items"][0]["document_id"].as_str().unwrap_or_default();
    let id = original["document_id"].as_str().unwrap_or_default();
    let path = format!("/documents/{manifest}/archive");
    let (status, preview) = app.get("alex", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let outcomes: Vec<_> = preview["rows"]
        .as_array()
        .expect("archive response field")
        .iter()
        .map(|r| r["outcome"].as_str().expect("archive response field"))
        .collect();
    assert_eq!(
        outcomes,
        [
            "exact",
            "conflict",
            "unmatched",
            "skipped",
            "exact",
            "source_unavailable"
        ],
        "{preview}"
    );
    let matched = preview["rows"][1]["matches"][0]["id"].as_str().context("match id")?;
    assert_eq!(preview["facts"][matched]["value"], "92");
    assert_eq!(preview["rows"][3]["line"], 5);
    assert_eq!(preview["rows"][3]["reasons"], json!(["invalid_line"]));
    assert_eq!(preview["rows"][5]["reasons"], json!(["bad_source"]));
    assert_eq!(app.get("sam", &path).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    assert_eq!(app.count("select count(*) from archive_record_source").await?, 0);

    let approval = json!({"version":preview["version"]});
    let (status, answer) = app.post("alex", &path, Some(approval.clone())).await?;
    assert_eq!((status, answer), (StatusCode::OK, json!({"accepted":2})));
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    assert_eq!(app.count("select count(*) from condition").await?, 1);
    assert_eq!(app.post("alex", &path, Some(approval)).await?.0, StatusCode::CONFLICT);

    for (id, bytes) in [(id, pdf.as_slice()), (manifest, sidecar.as_bytes())] {
        let req = Request::get(format!("/documents/{id}/file"))
            .header(header::COOKIE, app.cookie("alex").await?)
            .body(Body::empty())?;
        let (status, _, saved) = app.send_raw(req).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved, bytes);
    }
    let (_, stored_doc) = app.get("alex", &format!("/documents/{id}")).await?;
    assert_eq!(stored_doc["flags"]["sensitive"], true);
    let (_, facts) = app.get("alex", &format!("/documents/{id}/facts")).await?;
    assert_eq!(facts["facts"].as_array().expect("archive response field").len(), 2);
    let link = facts["facts"][0]["src_id"].as_str().unwrap_or_default();
    let (_, source) = app.get("alex", &format!("/sources/{link}")).await?;
    assert_eq!(source["location"]["page"], 1, "{source}");

    let (_, repeat) = upload().await?;
    assert_eq!(repeat["items"][0]["duplicate"], true);
    assert_eq!(repeat["items"][0]["document_id"], manifest);
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "linked");
    assert_eq!(preview["rows"][4]["outcome"], "linked");
    let (_, result) = app
        .post("alex", &path, Some(json!({"version":preview["version"]})))
        .await?;
    assert_eq!(result["accepted"], 0);
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    assert_eq!(app.count("select count(*) from archive_record_source").await?, 1);
    let (withdrawn, _) = app
        .post(
            "alex",
            &format!("/documents/{id}/retract"),
            Some(json!({"reason":"synthetic source withdrawn"})),
        )
        .await?;
    assert_eq!(withdrawn, StatusCode::OK);
    assert_eq!(
        app.count("select count(*) from observation where status = 'current'")
            .await?,
        1
    );
    assert_eq!(
        app.count("select count(*) from condition where status = 'current'")
            .await?,
        1
    );
    assert_eq!(
        app.get("alex", &format!("/sources/{link}")).await?.0,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

async fn candidate(app: &App, doc: Uuid) -> anyhow::Result<(Uuid, Value)> {
    Ok(sqlx::query_as(
        "select id, payload from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&app.rt.pool)
    .await?)
}

#[tokio::test]
async fn ordinary_reviewed_pdf_keeps_row_accept_and_edits() -> R {
    accept_and_edit_ordinary_reviewed_file(false).await
}

#[tokio::test]
async fn ordinary_reviewed_ocr_image_keeps_row_accept_and_edits() -> R {
    accept_and_edit_ordinary_reviewed_file(true).await
}

async fn accept_and_edit_ordinary_reviewed_file(image: bool) -> R {
    use base64::Engine as _;
    use ownhealth_ingest_pdf::{OcrPages, extract::extract, import_ocr, import_pdf};
    let pdf = glucose_pdf("LN-REVIEWED-SYNTHETIC");
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aYm0AAAAASUVORK5CYII=")?;
    let (name, bytes) = if image {
        ("synthetic.png", png.as_slice())
    } else {
        ("synthetic.pdf", pdf.as_slice())
    };
    let app = app().await?;
    let (status, upload) = app.upload("alex", &[("profile", "alex")], &[(name, bytes)]).await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let doc = serde_json::from_value(upload["items"][0]["document_id"].clone())?;
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
    if name.ends_with(".png") {
        let pages = OcrPages {
            pages: extract(&pdf)?.pdf.pages,
            engine: "test".into(),
            engine_version: "1".into(),
            check: Box::new(|_, _| (vec![], 0.90)),
        };
        import_ocr(&mut tx, &app.rt.blobs, doc, &pages, 0.95).await?;
    } else {
        import_pdf(&mut tx, &app.rt.blobs, doc, false).await?;
    }
    tx.commit().await?;
    let (id, _) = candidate(&app, doc).await?;
    let (status, accepted) = app
        .post(
            "alex",
            &format!("/review/{id}/accept"),
            Some(json!({"edits":{"printed_value":"94","value_num":"94"}})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{name}: {accepted}");
    let value: String = sqlx::query_scalar("select printed_value from observation where document_id = $1")
        .bind(doc)
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(value, "94");
    Ok(())
}

#[tokio::test]
async fn archive_fhir_and_ccda_upload_jobs_finish() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};
    ownhealth_ingest_structured::register();
    let app = app().await?;
    let inputs: [(&str, &[u8]); 2] = [
        (
            "synthetic.json",
            include_bytes!("../../../../fixtures/fhir/ips-alex.json"),
        ),
        ("synthetic.xml", include_bytes!("../../../../fixtures/ccda/ccd-1.xml")),
    ];
    let (status, result) = app
        .upload("alex", &[("profile", "alex"), ("archive", "true")], &inputs)
        .await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    let ctx = JobContext::new(app.rt.pool.clone(), app.rt.settings.clone(), app.rt.blobs.clone());
    for kind in ["import.fhir_bundle", "import.ccda"] {
        let job = run_one(&ctx, "core", Some(&[kind.into()])).await?.expect("archive job");
        let (state, result): (String, Option<Value>) = sqlx::query_as("select state, result from job where id = $1")
            .bind(job.id)
            .fetch_one(&app.rt.pool)
            .await?;
        assert_eq!(state, "done", "{kind}: {result:?}");
    }
    assert_eq!(app.count("select count(*) from document").await?, 2);
    Ok(())
}

#[tokio::test]
async fn matching_values_from_different_labs_require_individual_review() -> R {
    must_review_draw("Lab Sur", "2026-09-14T00:00:00Z").await
}

#[tokio::test]
async fn date_only_and_adjacent_utc_time_require_individual_review() -> R {
    must_review_draw("LabNorte", "2026-09-13T22:30:00Z").await
}

async fn must_review_draw(lab: &str, at: &str) -> R {
    let app = app().await?;
    let (file, _) = original(&app).await?;
    let source: Uuid = serde_json::from_value(file["document_id"].clone())?;
    let lab_doc = Uuid::new_v4();
    sqlx::query("insert into document (id, household_id, profile_id, mime, blob_sha256, provider_name, size_bytes) select $1, household_id, profile_id, mime, decode(repeat('ab', 32), 'hex'), $2, 1 from document where id = $3")
        .bind(lab_doc).bind(lab).bind(source).execute(&app.rt.pool).await?;
    let mut observation = lab_observation(&app, "92")?;
    observation.document_id = Some(lab_doc);
    observation.effective_at = at.parse()?;
    let target = store_lab(&app, &observation, EffectivePrecision::Unspecified).await?;
    let path = format!("/documents/{source}/archive");
    let (status, preview) = app.get("alex", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["rows"][0]["outcome"], "ambiguous", "{lab} {at}: {preview}");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target));
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":0}))
    );
    Ok(())
}

async fn sidecar_upload(app: &App, rows: &[Value]) -> anyhow::Result<(StatusCode, Value)> {
    let mut bytes = b"{\"schema\":\"ownhealth.clinical-archive/v1\"}\n".to_vec();
    for row in rows {
        serde_json::to_writer(&mut bytes, row)?;
        bytes.push(b'\n');
    }
    app.upload(
        "alex",
        &[("profile", "alex"), ("archive", "true")],
        &[("synthetic.jsonl", &bytes)],
    )
    .await
}

#[tokio::test]
async fn repeated_archive_rows_count_and_audit_only_the_created_source() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let row = lab_row(&file["sha256"], "92");
    let (status, sidecar) = sidecar_upload(&app, &[row.clone(), row]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let doc = sidecar["items"][0]["document_id"].as_str().unwrap_or_default();
    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let src: String = sqlx::query_scalar("select src_id from observation_link")
        .fetch_one(&app.rt.pool)
        .await?;
    let ids: Option<Vec<String>> =
        sqlx::query_scalar("select src_ids from audit_event where action = 'archive_approve'")
            .fetch_one(&app.rt.pool)
            .await?;
    assert_eq!(ids, Some(vec![src]));
    Ok(())
}

/// A sidecar that copies `mg/dL (calc)` without a method field reads the method from the note, as
/// the PDF derivation does, so it matches the calculated LDL saved from that row.
#[tokio::test]
async fn a_sidecar_reads_the_method_from_a_note_in_the_unit() -> R {
    let app = app().await?;
    let saved = ObservationIn::from_json(json!({
        "profile_id": app.family.profile("alex"),
        "source_kind": "self_reported", "printed_name": "LDL",
        "printed_value": "100", "value_num": "100", "printed_unit": "mg/dL (calc)", "unit_ucum": "mg/dL",
        "method": "calculated", "loinc": "13457-7",
        "derivation_version": "test", "alias_group": "ldl_c",
        "effective_at": "2026-09-14T00:00:00Z",
    }))?;
    store_lab(&app, &saved, EffectivePrecision::Date).await?;
    let (file, _) = original(&app).await?;
    let row = json!({
        "source": {"sha256": file["sha256"], "page": 1},
        "kind": "observation",
        "lab": {"alias_group":"ldl_c", "date":"2026-09-14", "name":"LDL", "value":"100", "unit":"mg/dL (calc)"}
    });
    let (status, sidecar) = sidecar_upload(&app, &[row]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let doc = sidecar["items"][0]["document_id"].as_str().unwrap_or_default();
    let (_, preview) = app.get("alex", &format!("/documents/{doc}/archive")).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    Ok(())
}

/// The preview reads a sidecar's unit cell as the import does (issue 383). An INR an older build saved
/// in `{INR}` from unread unit text (`xyz`) no longer matches that print exactly: the import now reads
/// no unit there. An INR saved from a cell with nothing printed (`-`) still does.
#[tokio::test]
async fn a_sidecar_reads_unread_unit_text_on_an_inr_as_the_import_does() -> R {
    let app = app().await?;
    for (unit, date) in [("-", "2026-09-14"), ("xyz", "2026-09-15")] {
        let saved = ObservationIn::from_json(json!({
            "profile_id": app.family.profile("alex"),
            "source_kind": "self_reported", "printed_name": "INR",
            "printed_value": "1.1", "value_num": "1.1", "printed_unit": unit, "unit_ucum": "{INR}",
            "loinc": "6301-6", "derivation_version": "test", "alias_group": "inr",
            "effective_at": format!("{date}T00:00:00Z"),
        }))?;
        store_lab(&app, &saved, EffectivePrecision::Date).await?;
    }
    let (file, _) = original(&app).await?;
    let row = |unit: &str, date: &str| {
        json!({
            "source": {"sha256": file["sha256"], "page": 1},
            "kind": "observation",
            "lab": {"alias_group":"inr", "date": date, "name":"INR", "value":"1.1", "unit": unit}
        })
    };
    let (status, sidecar) = sidecar_upload(&app, &[row("-", "2026-09-14"), row("xyz", "2026-09-15")]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let doc = sidecar["items"][0]["document_id"].as_str().unwrap_or_default();
    let (_, preview) = app.get("alex", &format!("/documents/{doc}/archive")).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_ne!(preview["rows"][1]["outcome"], "exact", "{preview}");
    Ok(())
}

#[tokio::test]
async fn reupload_retracted_sidecar_reopens_its_preview() -> R {
    let app = app().await?;
    let (status, uploaded) = sidecar_upload(&app, &[json!({"kind":"condition"})]).await?;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    let doc = uploaded["items"][0]["document_id"].as_str().unwrap_or_default();
    let (status, response) = app
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason":"synthetic test"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (status, uploaded) = sidecar_upload(&app, &[json!({"kind":"condition"})]).await?;
    assert_eq!(status, StatusCode::OK, "{uploaded}");
    assert_eq!(uploaded["items"][0]["document_id"], doc);
    assert_eq!(
        app.get("alex", &format!("/documents/{doc}/archive")).await?.0,
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn individual_decisions_require_a_compatible_target_and_can_close_a_linked_pdf() -> R {
    let app = app().await?;
    let same = saved_lab(&app, "92").await?;
    let different = saved_lab(&app, "103").await?;
    let (file, _) = original(&app).await?;
    let doc: Uuid = serde_json::from_value(file["document_id"].clone())?;
    let (status, sidecar) =
        sidecar_upload(&app, &[lab_row(&file["sha256"], "92"), lab_row(&file["sha256"], "111")]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let path = format!(
        "/documents/{}/archive",
        sidecar["items"][0]["document_id"]
            .as_str()
            .context("uploaded document id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "ambiguous");
    assert_eq!(preview["rows"][1]["outcome"], "conflict");
    for (key, target) in [("2", different), ("3", same)] {
        assert_eq!(
            app.post(
                "alex",
                &path,
                Some(json!({"version":preview["version"],"key":key,"target":target}))
            )
            .await?
            .0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"],"key":"2","target":same}))
        )
        .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "linked");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(same));
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_core::observations::retract_observation(&mut tx, different, "synthetic duplicate").await?;
    tx.commit().await?;
    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "linked");
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"],"key":preview["rows"][0]["key"]}))
        )
        .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    assert_eq!(
        app.count("select count(*) from review_item where kind = 'candidate_row' and status = 'accepted'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn archive_pdf_needs_archive_approval_and_saves_with_collection_precision() -> R {
    for (timing, precision) in [("date", "date"), ("exact", "exact")] {
        let app = app().await?;
        let (file, _) = original(&app).await?;
        let doc = serde_json::from_value(file["document_id"].clone())?;
        let (id, _) = candidate(&app, doc).await?;
        // the importer writes both keys from the same printed collection clock
        sqlx::query("update review_item set payload = payload || jsonb_build_object('archive_timing', $2::text, 'effective_precision', $3::text) where id = $1")
            .bind(id).bind(timing).bind(precision).execute(&app.rt.pool).await?;
        assert_eq!(
            app.post("alex", &format!("/review/{id}/accept"), Some(json!({})))
                .await?
                .0,
            StatusCode::CONFLICT
        );
        let (status, bulk) = app
            .post(
                "alex",
                "/review/bulk-accept",
                Some(json!({"document_id":doc,"min_row_conf":0})),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{bulk}");
        assert_eq!(bulk["accepted"], json!([]));
        assert_eq!(app.count("select count(*) from observation").await?, 0);
        let path = format!("/documents/{doc}/archive");
        let (_, preview) = app.get("alex", &path).await?;
        assert_eq!(preview["rows"][0]["outcome"], "unmatched", "{preview}");
        assert_eq!(
            app.post("alex", &path, Some(json!({"version":preview["version"],"key":id})))
                .await?,
            (StatusCode::OK, json!({"accepted":1}))
        );
        let saved: String = sqlx::query_scalar("select effective_precision from observation")
            .fetch_one(&app.rt.pool)
            .await?;
        assert_eq!(saved, precision);
    }
    Ok(())
}

#[tokio::test]
async fn archive_preview_withholds_sensitive_facts_from_reviewers_and_refuses_other_principals() -> R {
    let app = app().await?;
    let mut observation = lab_observation(&app, "92")?;
    observation.sensitivity = vec!["mental_health".into()];
    store_lab(&app, &observation, EffectivePrecision::Date).await?;
    let (file, _) = original(&app).await?;
    let doc = file["document_id"].as_str().context("uploaded document id")?;
    let path = format!("/documents/{doc}/archive");
    let grant = "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'caregiver', array['read:records', 'read:labs'])
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories";
    sqlx::query(grant)
        .bind(app.family.profile("alex"))
        .bind(app.family.user("sam"))
        .execute(&app.rt.pool)
        .await?;
    let (status, preview) = app.get("sam", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["rows"][0]["outcome"], "skipped", "{preview}");
    assert_eq!(preview["rows"][0]["matches"], json!([]));
    let decision = json!({"version":preview["version"],"key":preview["rows"][0]["key"]});
    assert_eq!(
        app.post("sam", &path, Some(decision.clone())).await?.0,
        StatusCode::CONFLICT
    );

    sqlx::query("update profile_grant set role = 'viewer' where profile_id = $1 and user_id = $2")
        .bind(app.family.profile("alex"))
        .bind(app.family.user("sam"))
        .execute(&app.rt.pool)
        .await?;
    assert_eq!(app.get("sam", &path).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(
        app.post("sam", &path, Some(decision.clone())).await?.0,
        StatusCode::NOT_FOUND
    );
    let pat = app.pat().await?;
    for method in [http::Method::GET, http::Method::POST] {
        let req = Request::builder()
            .method(method)
            .uri(&path)
            .header(header::AUTHORIZATION, format!("Bearer {pat}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(decision.to_string()))?;
        let (status, denied) = app.send(req).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
        assert_eq!(denied["detail"]["code"], "forbidden");
    }
    Ok(())
}

#[tokio::test]
async fn sidecar_and_support_files_are_private_attachments_and_source_reference_is_masked() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let (status, sidecar) = sidecar_upload(&app, &[lab_row(&file["sha256"], "92")]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let (status, support) = app
        .upload(
            "alex",
            &[("profile", "alex"), ("archive", "true")],
            &[("synthetic-notes.txt", b"Synthetic support notes")],
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{support}");
    let manifest = sidecar["items"][0]["document_id"]
        .as_str()
        .context("uploaded document id")?;
    let path = format!("/documents/{manifest}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    sqlx::query("insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'viewer', array['read:records', 'read:labs'])
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories")
        .bind(app.family.profile("alex")).bind(app.family.user("sam")).execute(&app.rt.pool).await?;
    let (status, list) = app.get("sam", "/profiles/alex/documents").await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    for id in [
        manifest,
        support["items"][0]["document_id"]
            .as_str()
            .context("uploaded document id")?,
    ] {
        assert!(
            !list["items"]
                .as_array()
                .context("document list items")?
                .iter()
                .any(|item| item["id"] == id)
        );
        assert_eq!(
            app.get("sam", &format!("/documents/{id}")).await?.0,
            StatusCode::NOT_FOUND
        );
        let req = Request::get(format!("/documents/{id}/file"))
            .header(header::COOKIE, app.cookie("alex").await?)
            .body(Body::empty())?;
        let (status, headers, _) = app.send_raw(req).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::CONTENT_DISPOSITION].to_str()?.starts_with("attachment"));
    }
    let src: String = sqlx::query_scalar("select src_id from observation_link")
        .fetch_one(&app.rt.pool)
        .await?;
    let (status, evidence) = app.get("alex", &format!("/sources/{src}")).await?;
    assert_eq!(status, StatusCode::OK, "{evidence}");
    assert!(
        evidence["import_ref"]
            .as_str()
            .is_some_and(|r| r.starts_with("archive:"))
    );
    let (status, evidence) = app.get("sam", &format!("/sources/{src}")).await?;
    assert_eq!(status, StatusCode::OK, "{evidence}");
    assert_eq!(evidence["import_ref"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn archive_save_rechecks_the_matches_after_waiting_for_a_manual_entry() -> R {
    use std::time::Duration;
    let app = app().await?;
    let (file, _) = original(&app).await?;
    let path = format!(
        "/documents/{}/archive",
        file["document_id"].as_str().context("uploaded document id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "unmatched");
    let mut blocker = app.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut blocker, app.family.profile("alex"), "glucose").await?;
    let (result, inserted) = tokio::join!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"],"key":preview["rows"][0]["key"]}))
        ),
        async {
            let wait = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select 1 from pg_locks waiting join pg_locks held using (database, classid, objid, objsubid)
                         where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                         and held.pid = pg_backend_pid() and not waiting.granted)",
                    ).fetch_one(&mut *blocker).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await;
            let result = if matches!(wait, Ok(Ok(()))) {
                saved_lab(&app, "92").await.map(|_| ())
            } else {
                anyhow::bail!("Archive approval did not wait for the manual entry lock");
            };
            blocker.commit().await?;
            result
        }
    );
    inserted?;
    assert_eq!(result?.0, StatusCode::CONFLICT);
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    Ok(())
}

#[tokio::test]
async fn five_thousand_sidecar_rows_use_batched_queries_for_preview_and_approval() -> R {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tracing::Instrument;
    use tracing_subscriber::{Layer, layer::SubscriberExt, registry::LookupSpan};

    struct SqlCount(Arc<AtomicUsize>);

    impl<S> Layer<S> for SqlCount
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
            if event.metadata().target() == "sqlx::query"
                && ctx
                    .event_scope(event)
                    .is_some_and(|mut scope| scope.any(|span| span.name() == "archive_query_budget"))
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let exact = lab_row(&file["sha256"], "92");
    let rows: Vec<_> = (0..5000)
        .map(|index| {
            let mut row = exact.clone();
            if index % 2 == 0 {
                row["lab"]["alias_group"] = json!(format!("synthetic-{index}"));
            }
            row
        })
        .collect();
    let (status, sidecar) = sidecar_upload(&app, &rows).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let path = format!(
        "/documents/{}/archive",
        sidecar["items"][0]["document_id"]
            .as_str()
            .context("uploaded document id")?
    );
    let queries = Arc::new(AtomicUsize::new(0));
    // Use one subscriber for both requests. Filter by span so parallel tests do not count.
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(SqlCount(queries.clone())))?;
    let (status, preview) = app
        .get("alex", &path)
        .instrument(tracing::info_span!("archive_query_budget"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["rows"].as_array().map(Vec::len), Some(5000));
    let preview_queries = queries.swap(0, Ordering::Relaxed);
    let approval = app
        .post("alex", &path, Some(json!({"version":preview["version"]})))
        .instrument(tracing::info_span!("archive_query_budget"))
        .await?;
    assert_eq!(approval, (StatusCode::OK, json!({"accepted":1})));
    let approval_queries = queries.load(Ordering::Relaxed);
    eprintln!("5,000 rows: {preview_queries} preview queries, {approval_queries} approval queries");
    assert!(
        (1..100).contains(&preview_queries),
        "preview SQL queries: {preview_queries}"
    );
    assert!(
        (1..100).contains(&approval_queries),
        "approval SQL queries: {approval_queries}"
    );
    Ok(())
}

#[tokio::test]
async fn archive_conflict_can_be_edited_and_saved_as_a_separate_pdf_reading() -> R {
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let (file, _) = original(&app).await?;
    let path = format!(
        "/documents/{}/archive",
        file["document_id"].as_str().context("uploaded document id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "conflict", "{preview}");
    assert_eq!(preview["rows"][0]["can_edit"], true);
    let edited = app
        .post(
            "alex",
            &path,
            Some(json!({
                "version":preview["version"], "key":preview["rows"][0]["key"], "edits":{"value_num":"94"}
            })),
        )
        .await?;
    assert_eq!(edited, (StatusCode::OK, json!({"accepted":1})));
    assert_eq!(
        app.count("select count(*) from observation where document_id is not null and value_num = 94")
            .await?,
        1
    );
    assert_eq!(
        app.count("select count(*) from observation where document_id is null and value_num = 103")
            .await?,
        1
    );
    let (printed, canonical, src): (String, Option<String>, String) = sqlx::query_as(
        "select printed_value, value_canonical::text, src_id from observation where document_id is not null",
    )
    .fetch_one(&app.rt.pool)
    .await?;
    assert_eq!(printed, "92");
    assert_eq!(canonical.as_deref(), Some("94"));
    let sources: Option<Vec<String>> =
        sqlx::query_scalar("select src_ids from audit_event where action = 'archive_approve'")
            .fetch_one(&app.rt.pool)
            .await?;
    assert_eq!(sources, Some(vec![src]));
    Ok(())
}

/// Correct the one row of the archive file `id`, and return the answer.
async fn correct_row(
    app: &App,
    id: Uuid,
    edits: Value,
    separate_for: Option<&str>,
) -> anyhow::Result<(StatusCode, Value)> {
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["can_edit"], true, "{preview}");
    let mut decision = json!({"version":preview["version"], "key":row["key"], "edits":edits});
    if let Some(question) = separate_for {
        decision["separate_for"] = json!(question);
    }
    app.post("alex", &path, Some(decision)).await
}

/// The correction is answered with the question, nothing is stored and the row stays open. Returns the saved
/// results it is about and its value for `separate_for`.
async fn asked(
    app: &App,
    id: Uuid,
    edits: Value,
    separate_for: Option<&str>,
) -> anyhow::Result<(BTreeSet<Uuid>, String)> {
    let before = app.count("select count(*) from observation").await?;
    let (status, answer) = correct_row(app, id, edits.clone(), separate_for).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{edits}: {answer}");
    assert_eq!(answer["detail"]["code"], "result_may_be_saved", "{edits}: {answer}");
    assert_eq!(app.count("select count(*) from observation").await?, before, "{edits}");
    let open = format!(
        "select count(*) from review_item where document_id = '{id}' and kind = 'candidate_row' and status = 'open'"
    );
    assert_eq!(app.count(&open).await?, 1, "{edits}");
    let question = answer["detail"]["question"].as_str().context("the question")?;
    assert!(question.starts_with("v1:"), "{answer}");
    let saved = serde_json::from_value(answer["detail"]["result_ids"].clone())?;
    Ok((saved, question.to_owned()))
}

async fn assert_asked(app: &App, id: Uuid, edits: Value) -> R {
    asked(app, id, edits, None).await?;
    Ok(())
}

/// The same correction is stored when the person says that it is a result of its own.
async fn assert_94_asked_then_stored(app: &App, id: Uuid) -> R {
    let edits = json!({"value_num":"94"});
    let (_, question) = asked(app, id, edits.clone(), None).await?;
    let before = app.count("select count(*) from observation").await?;
    let (status, answer) = correct_row(app, id, edits, Some(&question)).await?;
    assert_eq!((status, answer), (StatusCode::OK, json!({"accepted":1})));
    assert_eq!(app.count("select count(*) from observation").await?, before + 1);
    let stored = format!("select count(*) from observation where document_id = '{id}' and value_num = 94");
    assert_eq!(app.count(&stored).await?, 1);
    Ok(())
}

/// #652: the row prints 92 mg/dL. A correction of its value, its unit or its test can make it a saved result.
#[tokio::test]
async fn a_corrected_archive_row_that_may_be_saved_already_is_stored_only_after_the_question() -> R {
    let app = app().await?;
    saved_lab(&app, "94").await?;
    let mut other_unit = lab_observation(&app, "5.1")?;
    other_unit.printed_unit = Some("mmol/L".into());
    other_unit.unit_ucum = Some("mmol/L".into());
    store_lab(&app, &other_unit, EffectivePrecision::Date).await?;
    let mut other_test = lab_observation(&app, "92")?;
    other_test.printed_name = "Colesterol LDL".into();
    other_test.alias_group = "ldl_c".into();
    store_lab(&app, &other_test, EffectivePrecision::Date).await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    assert_asked(&app, id, json!({"value_num":"5.1", "unit_ucum":"mmol/L"})).await?;
    assert_asked(&app, id, json!({"alias_group":"ldl_c"})).await?;
    assert_94_asked_then_stored(&app, id).await
}

/// A saved LDL result of 92 mg/dL, written as `printed`. The preview of a glucose row does not show it.
async fn saved_ldl(app: &App, printed: &str) -> anyhow::Result<Uuid> {
    let mut obs = lab_observation(app, "92")?;
    obs.printed_name = "Colesterol LDL".into();
    obs.printed_value = printed.into();
    obs.alias_group = "ldl_c".into();
    store_lab(app, &obs, EffectivePrecision::Date).await
}

/// The correction that turns the glucose row of 92 mg/dL into that LDL result.
fn to_ldl() -> Value {
    json!({"alias_group":"ldl_c"})
}

/// An archive file whose glucose row of 92 mg/dL can be corrected: a saved glucose result has another value.
async fn correctable_row(app: &App) -> anyhow::Result<Uuid> {
    saved_lab(app, "103").await?;
    upload_archive_pdf(app, &glucose_report("14/09/2026", "70 - 110")).await
}

async fn preview_version(app: &App, id: Uuid) -> anyhow::Result<Value> {
    let (status, preview) = app.get("alex", &format!("/documents/{id}/archive")).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    Ok(preview["version"].clone())
}

async fn retract(app: &App, result: Uuid) -> R {
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_core::observations::retract_observation(&mut conn, result, "typed twice").await?;
    Ok(())
}

/// The answer counts for the saved results that the question was about. Another one, which the preview does not show,
/// is asked about too.
#[tokio::test]
async fn a_result_saved_after_the_question_is_asked_about_too() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let first = saved_ldl(&app, "92").await?;
    let version = preview_version(&app, id).await?;
    let (saved, question) = asked(&app, id, to_ldl(), None).await?;
    assert_eq!(saved, BTreeSet::from([first]));
    let second = saved_ldl(&app, "92.0").await?;
    assert_eq!(preview_version(&app, id).await?, version);
    let (saved, again) = asked(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(saved, BTreeSet::from([first, second]));
    assert_ne!(again, question);
    let stored = correct_row(&app, id, to_ldl(), Some(&again)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    Ok(())
}

/// A corrected result is another version, so the question about the earlier one does not cover it.
#[tokio::test]
async fn a_result_corrected_after_the_question_is_asked_about_again() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let first = saved_ldl(&app, "92").await?;
    let version = preview_version(&app, id).await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    let mut corrected = lab_observation(&app, "92")?;
    corrected.printed_name = "LDL".into();
    corrected.alias_group = "ldl_c".into();
    let mut conn = app.rt.pool.acquire().await?;
    let second = ownhealth_core::observations::supersede_observation_with_precision(
        &mut conn,
        first,
        &corrected,
        &SrcRef::New(SrcIn::manual(Some(app.family.user("alex")))),
        "person",
        "typing error",
        None,
        EffectivePrecision::Date,
    )
    .await?;
    drop(conn);
    assert_eq!(preview_version(&app, id).await?, version);
    let (saved, _) = asked(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(saved, BTreeSet::from([second.id]));
    Ok(())
}

/// One of two results is withdrawn: the question is another one. Without any left there is no question.
#[tokio::test]
async fn a_result_withdrawn_after_the_question_changes_the_question() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let first = saved_ldl(&app, "92").await?;
    let second = saved_ldl(&app, "92.0").await?;
    let version = preview_version(&app, id).await?;
    let (saved, question) = asked(&app, id, to_ldl(), None).await?;
    assert_eq!(saved, BTreeSet::from([first, second]));
    retract(&app, second).await?;
    assert_eq!(preview_version(&app, id).await?, version);
    let (saved, _) = asked(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(saved, BTreeSet::from([first]));
    retract(&app, first).await?;
    let stored = correct_row(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    Ok(())
}

/// The answer counts for the edits it was given on, in any order of their names.
#[tokio::test]
async fn an_answer_does_not_count_for_other_edits() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let result = saved_ldl(&app, "92").await?;
    let version = preview_version(&app, id).await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    let with_unit = json!({"alias_group":"ldl_c", "unit_ucum":"mg/dL"});
    let (saved, question) = asked(&app, id, with_unit, Some(&question)).await?;
    assert_eq!(saved, BTreeSet::from([result]));
    assert_eq!(preview_version(&app, id).await?, version);
    let turned = json!({"unit_ucum":"mg/dL", "alias_group":"ldl_c"});
    let stored = correct_row(&app, id, turned, Some(&question)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    Ok(())
}

/// Two rows of one file can become the same saved result. The answer for one says nothing about the other.
#[tokio::test]
async fn an_answer_does_not_count_for_another_row() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let mut total = lab_observation(&app, "150")?;
    total.printed_name = "Colesterol total".into();
    total.alias_group = "total_cholesterol".into();
    store_lab(&app, &total, EffectivePrecision::Date).await?;
    let result = saved_ldl(&app, "92").await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-ARCHIVE-TWO-ROWS",
        pages: vec![vec![
            LabRow::new("Glucosa", "92", "mg/dL", "70 - 110"),
            LabRow::new("Colesterol total", "182", "mg/dL", "< 200"),
        ]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let rows = preview["rows"].as_array().context("rows")?;
    assert_eq!(rows.len(), 2, "{preview}");
    assert!(rows.iter().all(|row| row["can_edit"] == true), "{preview}");
    let mut question = Value::Null;
    for row in rows {
        // the second row is sent with the answer to the question about the first one
        let decision = json!({
            "version":preview["version"], "key":row["key"], "separate_for":question,
            "edits":{"alias_group":"ldl_c", "value_num":"92"},
        });
        let (status, answer) = app.post("alex", &path, Some(decision)).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["detail"]["code"], "result_may_be_saved", "{answer}");
        assert_eq!(answer["detail"]["result_ids"], json!([result]), "{answer}");
        assert_ne!(answer["detail"]["question"], question, "{answer}");
        question = answer["detail"]["question"].clone();
    }
    assert_eq!(app.count("select count(*) from observation").await?, 3);
    Ok(())
}

/// An answer to an older preview is refused as any decision on it, before the question.
#[tokio::test]
async fn an_answer_does_not_open_an_older_preview() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    saved_ldl(&app, "92").await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    saved_lab(&app, "104").await?;
    let decision = json!({
        "version":preview["version"], "key":preview["rows"][0]["key"], "edits":to_ldl(), "separate_for":question,
    });
    let (status, answer) = app.post("alex", &path, Some(decision)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "conflict", "{answer}");
    assert_eq!(app.count("select count(*) from observation").await?, 3);
    Ok(())
}

/// The answer counts for the preview it was given on. With the version of the new preview it is asked again, although
/// the same saved results are named.
#[tokio::test]
async fn an_answer_to_the_question_of_an_older_preview_is_asked_again() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    saved_ldl(&app, "92").await?;
    let before = preview_version(&app, id).await?;
    let (saved, question) = asked(&app, id, to_ldl(), None).await?;
    // another glucose of that day: the row shows it, and the question about the LDL result does not name it
    saved_lab(&app, "104").await?;
    assert_ne!(preview_version(&app, id).await?, before);
    let (named, next) = asked(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(named, saved);
    assert_ne!(next, question);
    let stored = correct_row(&app, id, to_ldl(), Some(&next)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    assert_eq!(app.count("select count(*) from observation").await?, 4);
    Ok(())
}

/// Only the value of the question is an answer to it.
#[tokio::test]
async fn a_made_up_answer_is_asked_again() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    saved_ldl(&app, "92").await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let zeros = format!("v1:{}", "0".repeat(64));
    for (name, value) in [
        ("separate_for", json!(zeros)),
        ("separate_for", json!("")),
        ("separate_for", Value::Null),
        ("separate", json!(true)),
    ] {
        let mut decision = json!({"version":preview["version"], "key":preview["rows"][0]["key"], "edits":to_ldl()});
        decision[name] = value.clone();
        let (status, answer) = app.post("alex", &path, Some(decision)).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{name} {value}: {answer}");
        assert_eq!(
            answer["detail"]["code"], "result_may_be_saved",
            "{name} {value}: {answer}"
        );
    }
    assert_eq!(app.count("select count(*) from observation").await?, 2);
    Ok(())
}

/// An audit row of the question: the document, how many results it named, and their sources.
type ShownResults = (Vec<String>, i32, Vec<String>);

/// The question names saved results, so the audit records who was shown them, with their sources. Nothing else of the
/// refused accept stays, and an accept that is refused for another reason leaves no such record.
#[tokio::test]
async fn the_audit_records_the_saved_results_that_a_question_names() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let results = BTreeSet::from([saved_ldl(&app, "92").await?, saved_ldl(&app, "92.0").await?]);
    let sources: Vec<String> = sqlx::query_scalar("select src_id from observation where id = any($1) order by id")
        .bind(Vec::from_iter(results.clone()))
        .fetch_all(&app.rt.pool)
        .await?;
    let recorded = async || -> anyhow::Result<Vec<ShownResults>> {
        Ok(sqlx::query_as(
            "select resource_ids, rows_out, src_ids from audit_event \
             where action = 'archive_match' and actor_id = $1 and profile_id = $2 order by id",
        )
        .bind(app.family.user("alex"))
        .bind(app.family.profile("alex"))
        .fetch_all(&app.rt.pool)
        .await?)
    };
    let row = json!({"version":preview_version(&app, id).await?, "key":"no such row", "edits":to_ldl()});
    let (status, answer) = app.post("alex", &format!("/documents/{id}/archive"), Some(row)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "conflict", "{answer}");
    assert!(recorded().await?.is_empty());

    let (named, question) = asked(&app, id, to_ldl(), None).await?;
    assert_eq!(named, results);
    let event = (vec![id.to_string()], 2, sources);
    assert_eq!(recorded().await?, std::slice::from_ref(&event));
    let accepted = "select count(*) from audit_event where action = 'archive_approve'";
    assert_eq!(app.count(accepted).await?, 0);

    // the answer stores the row, and that is the accept's own record
    let stored = correct_row(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    assert_eq!(recorded().await?, [event]);
    assert_eq!(app.count(accepted).await?, 1);
    Ok(())
}

/// The value comes from health data: no table keeps it, so neither the audit nor an export holds it.
#[tokio::test]
async fn the_answer_is_kept_nowhere() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    saved_ldl(&app, "92").await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    let stored = correct_row(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(stored, (StatusCode::OK, json!({"accepted":1})));
    let holding = async |text: &str| -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "select (select count(*) from audit_event t where strpos(t::text, $1) > 0)
                  + (select count(*) from review_item t where strpos(t::text, $1) > 0)
                  + (select count(*) from observation t where strpos(t::text, $1) > 0)
                  + (select count(*) from src t where strpos(t::text, $1) > 0)",
        )
        .bind(text)
        .fetch_one(&app.rt.pool)
        .await?)
    };
    assert!(holding(&id.to_string()).await? > 0);
    assert_eq!(holding(question.trim_start_matches("v1:")).await?, 0);
    Ok(())
}

/// The answer says that a saved result is another one. It does not let a row replace a result that has a newer version.
#[tokio::test]
async fn an_answer_does_not_replace_a_result_with_a_newer_version() -> R {
    let app = app().await?;
    let old = saved_lab(&app, "104").await?;
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_core::observations::supersede_observation_with_precision(
        &mut conn,
        old,
        &lab_observation(&app, "103")?,
        &SrcRef::New(SrcIn::manual(Some(app.family.user("alex")))),
        "person",
        "typing error",
        None,
        EffectivePrecision::Date,
    )
    .await?;
    drop(conn);
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    sqlx::query(
        "update review_item set payload = payload || jsonb_build_object('supersedes', $2::text)
         where document_id = $1 and kind = 'candidate_row'",
    )
    .bind(id)
    .bind(old.to_string())
    .execute(&app.rt.pool)
    .await?;
    saved_ldl(&app, "92").await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    let (status, answer) = correct_row(&app, id, to_ldl(), Some(&question)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "conflict", "{answer}");
    assert_eq!(app.count("select count(*) from observation").await?, 3);
    Ok(())
}

/// #652: a value that no saved result holds is stored at once. Another category than lab results does not count.
#[tokio::test]
async fn a_corrected_archive_row_without_a_saved_match_is_stored_at_once() -> R {
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let mut exam = lab_observation(&app, "94")?;
    exam.category = "exam".into();
    store_lab(&app, &exam, EffectivePrecision::Date).await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    let (status, answer) = correct_row(&app, id, json!({"value_num":"94"}), None).await?;
    assert_eq!((status, answer), (StatusCode::OK, json!({"accepted":1})));
    Ok(())
}

/// #652: the preview lists ten saved results of a row. A match is found among more than that.
#[tokio::test]
async fn a_corrected_archive_row_is_compared_with_every_saved_result_of_its_day() -> R {
    let app = app().await?;
    for value in 101..=111 {
        saved_lab(&app, &value.to_string()).await?;
    }
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    for value in 101..=111 {
        assert_asked(&app, id, json!({"value_num":value.to_string()})).await?;
    }
    Ok(())
}

/// #652: a row that waits for another reason shows no list of matches. Saving it as it is asks too.
#[tokio::test]
async fn a_skipped_archive_row_that_may_be_saved_already_asks_too() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    sqlx::query(
        "update review_item set reasons = array['duplicate'] where document_id = $1 and kind = 'candidate_row'",
    )
    .bind(id)
    .execute(&app.rt.pool)
    .await?;
    assert_asked(&app, id, json!({})).await
}

/// #652: the answer is for one corrected row, never for a batch, a link or a row without a correction.
#[tokio::test]
async fn an_archive_decision_without_a_correction_cannot_be_separate() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92").await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let (version, key) = (&preview["version"], &preview["rows"][0]["key"]);
    for decision in [
        json!({"version":version, "separate_for":"v1:0"}),
        json!({"version":version, "key":key, "separate_for":"v1:0"}),
        json!({"version":version, "key":key, "target":target, "separate_for":"v1:0"}),
        json!({"version":version, "edits":{"value_num":"94"}, "separate_for":"v1:0"}),
    ] {
        let (status, answer) = app.post("alex", &path, Some(decision.clone())).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{decision}: {answer}");
    }
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    Ok(())
}

/// #652: a result typed by hand can name its lab. The person says that another lab is another result.
#[tokio::test]
async fn a_corrected_archive_row_of_another_lab_is_stored_after_the_question() -> R {
    let app = app().await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    let mut tx = app.rt.pool.begin().await?;
    let src = SrcIn {
        lab: Some("Lab Sur".into()),
        ..SrcIn::manual(Some(app.family.user("alex")))
    };
    commit_observation(
        &mut tx,
        &lab_observation(&app, "94")?,
        &SrcRef::New(src),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    tx.commit().await?;
    assert_94_asked_then_stored(&app, id).await
}

/// #652: a reviewer without sensitive access gets the same answer with and without a sensitive result.
#[tokio::test]
async fn a_correction_tells_a_reviewer_nothing_about_a_sensitive_result() -> R {
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories)
         values ($1, $2, 'caregiver', array['read:records', 'read:labs'])
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories",
    )
    .bind(app.family.profile("alex"))
    .bind(app.family.user("sam"))
    .execute(&app.rt.pool)
    .await?;
    let path = format!("/documents/{id}/archive");
    let correct = async || -> anyhow::Result<(Value, StatusCode, Value)> {
        let (status, preview) = app.get("sam", &path).await?;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["rows"][0]["can_edit"], false, "{preview}");
        let key = &preview["rows"][0]["key"];
        let decision = json!({"version":preview["version"], "key":key, "edits":{"value_num":"94"}});
        let (status, answer) = app.post("sam", &path, Some(decision)).await?;
        Ok((preview, status, answer))
    };
    let without = correct().await?;
    assert_eq!(without.1, StatusCode::CONFLICT, "{without:?}");
    let mut sensitive = lab_observation(&app, "94")?;
    sensitive.sensitivity = vec!["mental_health".into()];
    store_lab(&app, &sensitive, EffectivePrecision::Date).await?;
    assert_eq!(correct().await?, without);
    // the result is there: a reviewer who may read it is asked
    assert_asked(&app, id, json!({"value_num":"94"})).await
}

/// #652: a result that is saved by hand while the correction waits for its turn is found.
#[tokio::test]
async fn a_corrected_archive_row_is_compared_after_waiting_for_a_manual_entry() -> R {
    use std::time::Duration;
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
    let mut blocker = app.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut blocker, app.family.profile("alex"), "glucose").await?;
    let (answer, inserted) = tokio::join!(correct_row(&app, id, json!({"value_num":"94"}), None), async {
        let wait = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_locks waiting join pg_locks held using (database, classid, objid, objsubid)
                     where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                     and held.pid = pg_backend_pid() and not waiting.granted)",
                )
                .fetch_one(&mut *blocker)
                .await?;
                if waiting {
                    break Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let result = if matches!(wait, Ok(Ok(()))) {
            saved_lab(&app, "94").await.map(|_| ())
        } else {
            Err(anyhow::anyhow!("The correction did not wait for the manual entry lock"))
        };
        blocker.commit().await?;
        result
    });
    inserted?;
    let (status, answer) = answer?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "result_may_be_saved", "{answer}");
    assert_eq!(
        app.count("select count(*) from observation where document_id is not null")
            .await?,
        0
    );
    Ok(())
}

/// The same for the second request: the answer is compared after the wait, with the result saved meanwhile.
#[tokio::test]
async fn an_answer_is_compared_after_waiting_for_a_manual_entry() -> R {
    let app = app().await?;
    let id = correctable_row(&app).await?;
    let first = saved_ldl(&app, "92").await?;
    let (_, question) = asked(&app, id, to_ldl(), None).await?;
    let mut blocker = app.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut blocker, app.family.profile("alex"), "ldl_c").await?;
    let (answer, second) = tokio::join!(correct_row(&app, id, to_ldl(), Some(&question)), async {
        let second = match lock_wait(&app.rt.pool, None, &["advisory"]).await {
            Ok(()) => saved_ldl(&app, "92.0").await,
            Err(e) => Err(e),
        };
        blocker.commit().await?;
        second
    });
    let second = second?;
    let (status, answer) = answer?;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "result_may_be_saved", "{answer}");
    let saved: BTreeSet<Uuid> = serde_json::from_value(answer["detail"]["result_ids"].clone())?;
    assert_eq!(saved, BTreeSet::from([first, second]));
    assert_ne!(answer["detail"]["question"], json!(question), "{answer}");
    assert_eq!(
        app.count("select count(*) from observation where document_id is not null")
            .await?,
        0
    );
    Ok(())
}

/// #647: a row that an earlier version left on the day of the other order is not linked to a result of that day,
/// neither alone nor in a batch.
#[tokio::test]
async fn an_archive_row_on_the_misread_day_is_not_linked() -> R {
    let app = app().await?;
    // the saved result and the row are on 10 September, one of the two days of the printed date. The earlier version
    // did not keep how the date was read.
    let day = "2026-09-10T00:00:00Z";
    let mut saved = lab_observation(&app, "92")?;
    saved.effective_at = day.parse()?;
    let target = store_lab(&app, &saved, EffectivePrecision::Date).await?;
    let (file, _) = original(&app).await?;
    let doc: Uuid = serde_json::from_value(file["document_id"].clone())?;
    sqlx::query(
        "update review_item set payload = jsonb_set(payload - 'date_read_in', '{observation,effective_at}', $2) \
         where document_id = $1",
    )
    .bind(doc)
    .bind(json!(day))
    .execute(&app.rt.pool)
    .await?;
    let read = |day: &str| json!({"birth": null, "collected": day, "reported": null});
    let choose = async |order: &str| -> R {
        sqlx::query("update document set flags = flags || $2 where id = $1")
            .bind(doc)
            .bind(json!({"date_order": {
                "printed": read("09/10/2026"), "short_year": false, "unclear": true,
                "read_as": order, "chosen": order,
                "readings": {"day_first": read("2026-10-09"), "month_first": read("2026-09-10")},
            }}))
            .execute(&app.rt.pool)
            .await?;
        Ok(())
    };
    let path = format!("/documents/{doc}/archive");
    choose("day_first").await?;
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["outcome"], "exact", "{preview}");
    let batch = json!({"version":preview["version"]});
    let alone = json!({"version":preview["version"], "key":row["key"], "target":target});
    for decision in [batch.clone(), alone] {
        let (status, answer) = app.post("alex", &path, Some(decision)).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["detail"]["code"], "date_order_unanswered", "{answer}");
    }
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    assert_eq!(
        app.count("select count(*) from review_item where kind = 'candidate_row' and status = 'open'")
            .await?,
        1
    );
    // on the day of the chosen order it is linked
    choose("month_first").await?;
    assert_eq!(
        app.post("alex", &path, Some(batch)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    Ok(())
}

/// #647: the order of a report is changed and changed back while an archive row is rejected, and the same result was
/// saved by hand meanwhile. The reopened row still matches that result and is linked to it, so it is stored once.
#[tokio::test]
async fn a_rejected_archive_row_keeps_its_match_when_the_order_changes_and_changes_back() -> R {
    let app = app().await?;
    let (file, _) = original(&app).await?;
    let doc: Uuid = serde_json::from_value(file["document_id"].clone())?;
    let read = |day: &str| json!({"birth": null, "collected": day, "reported": null});
    sqlx::query("update document set flags = flags || $2 where id = $1")
        .bind(doc)
        .bind(json!({"date_order": {
            "printed": read("10/09/2026"), "short_year": false, "unclear": true,
            "read_as": "day_first", "chosen": null,
            "readings": {"day_first": read("2026-09-10"), "month_first": read("2026-10-09")},
        }}))
        .execute(&app.rt.pool)
        .await?;
    // the file itself prints a clear date, which the row says
    sqlx::query("update review_item set payload = payload - 'date_read_in' where document_id = $1")
        .bind(doc)
        .execute(&app.rt.pool)
        .await?;
    let row: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'candidate_row'")
        .bind(doc)
        .fetch_one(&app.rt.pool)
        .await?;
    let answer = |order: &str| Some(json!({"document_id": doc, "order": order}));
    let (status, answered) = app.post("alex", "/review/date-order", answer("day_first")).await?;
    assert_eq!(
        (status, &answered["held"]),
        (StatusCode::OK, &json!([row])),
        "{answered}"
    );
    let reason = Some(json!({"reason": "misread"}));
    let (status, rejected) = app.post("alex", &format!("/review/{row}/reject"), reason).await?;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    let mut saved = lab_observation(&app, "92")?;
    saved.effective_at = "2026-09-10T00:00:00Z".parse()?;
    let target = store_lab(&app, &saved, EffectivePrecision::Date).await?;
    for order in ["month_first", "day_first"] {
        let (status, answered) = app.post("alex", "/review/date-order", answer(order)).await?;
        assert_eq!(
            (status, &answered["changed"]),
            (StatusCode::OK, &json!(true)),
            "{answered}"
        );
    }
    let (status, reopened) = app.post("alex", &format!("/review/{row}/reopen"), None).await?;
    assert_eq!(status, StatusCode::OK, "{reopened}");

    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(preview["rows"][0]["can_edit"], false, "{preview}");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target), "{preview}");
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    Ok(())
}

#[tokio::test]
async fn uncertain_identity_needs_explicit_approval_of_the_saved_reading() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let doc: Uuid = serde_json::from_value(file["document_id"].clone())?;
    sqlx::query("update document set identity_match = 'hinted' where id = $1")
        .bind(doc)
        .execute(&app.rt.pool)
        .await?;
    let path = format!("/documents/{doc}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "identity", "{preview}");
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":0}))
    );
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({
                "version":preview["version"], "key":preview["rows"][0]["key"], "target":target
            }))
        )
        .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    Ok(())
}

#[tokio::test]
async fn sidecar_skip_reasons_explain_unknown_fields_and_missing_scope() -> R {
    let app = app().await?;
    let (file, _) = original(&app).await?;
    let row = lab_row(&file["sha256"], "92");
    let mut unknown = row.clone();
    unknown["unexpected"] = json!("synthetic");
    let (status, sidecar) = sidecar_upload(&app, &[unknown, row]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'caregiver', array['read:records', 'read:sensitive'])
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories",
    ).bind(app.family.profile("alex")).bind(app.family.user("sam")).execute(&app.rt.pool).await?;
    let path = format!(
        "/documents/{}/archive",
        sidecar["items"][0]["document_id"]
            .as_str()
            .context("uploaded document id")?
    );
    let (status, preview) = app.get("sam", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["rows"][0]["reasons"], json!(["unknown_field"]));
    assert_eq!(preview["rows"][1]["reasons"], json!(["needs_scope"]));
    assert_eq!(preview["rows"][1]["label"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn sidecar_checks_the_printed_value_against_the_numeric_value() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let mut contradictory = lab_row(&file["sha256"], "192");
    contradictory["lab"]["numeric_value"] = json!(92);
    let mut equivalent = lab_row(&file["sha256"], "92,0");
    equivalent["lab"]["numeric_value"] = json!(92.0);
    let (status, sidecar) = sidecar_upload(&app, &[contradictory, equivalent]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let path = format!(
        "/documents/{}/archive",
        sidecar["items"][0]["document_id"].as_str().context("id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "conflict", "{preview}");
    assert_eq!(preview["rows"][0]["matches"][0]["exact"], false);
    assert_eq!(preview["rows"][1]["outcome"], "exact");
    Ok(())
}

#[tokio::test]
async fn archive_candidate_details_are_bounded_and_overflow_needs_review() -> R {
    let app = app().await?;
    for _ in 0..25 {
        saved_lab(&app, "92").await?;
    }
    let (file, _) = original(&app).await?;
    let (status, sidecar) = sidecar_upload(&app, &[lab_row(&file["sha256"], "92")]).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let path = format!(
        "/documents/{}/archive",
        sidecar["items"][0]["document_id"].as_str().context("id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["matches_truncated"], true, "{row}");
    assert_eq!(row["matches"].as_array().context("matches")?.len(), 10);
    assert_eq!(row["outcome"], "ambiguous");
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":0}))
    );
    Ok(())
}

#[tokio::test]
async fn archive_sidecar_upload_reads_the_whole_header_and_promotes_support() -> R {
    let app = app().await?;
    let bytes = format!(
        "{{\"schema\":\"ownhealth.clinical-archive/v1\"{}}}\n{{}}\n",
        " ".repeat(4096)
    );
    let fields = [("profile", "alex"), ("archive", "true")];
    let (status, support) = app.upload("alex", &fields, &[("notes.txt", bytes.as_bytes())]).await?;
    assert_eq!(status, StatusCode::OK, "{support}");
    let id = support["items"][0]["document_id"].as_str().context("id")?;
    let (status, sidecar) = app
        .upload("alex", &fields, &[("notes.jsonl", bytes.as_bytes())])
        .await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    assert_eq!(sidecar["items"][0]["document_id"], id);
    assert_eq!(
        app.get("alex", &format!("/documents/{id}/archive")).await?.0,
        StatusCode::OK
    );
    assert_eq!(
        app.upload("alex", &fields, &[("notes.txt", bytes.as_bytes())]).await?.0,
        StatusCode::OK
    );
    assert_eq!(
        app.get("alex", &format!("/documents/{id}/archive")).await?.0,
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn oversized_archive_sidecar_does_not_publish_a_blob() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let app = app().await?;
    let mut bytes = b"{\"schema\":\"ownhealth.clinical-archive/v1\"}\n".to_vec();
    bytes.resize(ownhealth_core::archive::MAX_BYTES + 1, b' ');
    let sha = sha256_hex(&bytes)?;
    let (status, response) = app
        .upload(
            "alex",
            &[("profile", "alex"), ("archive", "true")],
            &[("large.jsonl", &bytes)],
        )
        .await?;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{response}");
    assert!(
        !app.rt
            .blobs
            .exists(BlobOwner::Profile(app.family.profile("alex")), &sha)
    );
    Ok(())
}

#[tokio::test]
async fn an_active_ordinary_pdf_cannot_be_staged_by_duplicate_archive_upload() -> R {
    let app = app().await?;
    let pdf = glucose_pdf("LN-DUPLICATE");
    let files = [("ordinary.pdf", pdf.as_slice())];
    let (status, upload) = app.upload("alex", &[("profile", "alex")], &files).await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let (status, upload) = app
        .upload("alex", &[("profile", "alex"), ("archive", "true")], &files)
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{upload}");
    Ok(())
}

#[tokio::test]
async fn ordinary_and_reviewed_reuploads_clear_retracted_archive_pdf_intake() -> R {
    for reviewed in [false, true] {
        let app = app().await?;
        let (file, pdf) = original(&app).await?;
        let id = file["document_id"].as_str().context("id")?;
        assert_eq!(
            app.post(
                "alex",
                &format!("/documents/{id}/retract"),
                Some(json!({"reason":"synthetic test"}))
            )
            .await?
            .0,
            StatusCode::OK
        );
        if reviewed {
            approve_reviewed_pdf(&app, &pdf).await?;
        } else {
            let (status, upload) = app
                .upload("alex", &[("profile", "alex")], &[("ordinary.pdf", &pdf)])
                .await?;
            assert_eq!(status, StatusCode::OK, "{upload}");
            assert_eq!(upload["items"][0]["document_id"], id);
        }
        let (_, doc) = app.get("alex", &format!("/documents/{id}")).await?;
        assert_eq!(doc["status"], "active", "{doc}");
        assert_eq!(doc["flags"]["archive_source"], Value::Null, "{doc}");
        // Archive intake also forced reviewed ingest; only a reviewed reupload keeps it.
        assert_eq!(
            doc["flags"]["reviewed_ingest"],
            json!(reviewed.then_some(true)),
            "{doc}"
        );
        assert_eq!(
            app.get("alex", &format!("/documents/{id}/archive")).await?.0,
            StatusCode::NOT_FOUND
        );
        if !reviewed {
            // The ordinary reupload imports as a fresh ordinary upload: its clean row saves itself.
            let doc_id: Uuid = id.parse()?;
            let mut tx = app.rt.pool.begin().await?;
            let summary = ownhealth_ingest_pdf::import_pdf(&mut tx, &app.rt.blobs, doc_id, true).await?;
            tx.commit().await?;
            let open = app
                .count(&format!(
                    "select count(*) from review_item where document_id = '{doc_id}' and status = 'open'
                     and kind = 'candidate_row'"
                ))
                .await?;
            let saved = app
                .count(&format!(
                    "select count(*) from observation where document_id = '{doc_id}' and status = 'current'"
                ))
                .await?;
            assert_eq!((open, saved), (0, 1), "{}", summary.to_value());
        }
    }
    Ok(())
}

async fn approve_reviewed_pdf(app: &App, bytes: &[u8]) -> R {
    use ownhealth_core::access::Principal;
    use ownhealth_core::documents::import_transfer::{self, BeginImport, DocumentFormat, ImportKind, TransferAccess};

    let pat = app.pat().await?;
    let mut tx = app.rt.pool.begin().await?;
    let token = ownhealth_auth::tokens::verify_token(&mut tx, &pat)
        .await?
        .and_then(|p| p.token_id)
        .context("token id")?;
    let access = TransferAccess::for_mcp_token(&mut tx, token, app.family.profile("alex")).await?;
    let staged = import_transfer::begin_document(
        &mut tx,
        &app.rt.blobs,
        &access,
        BeginImport {
            kind: ImportKind::Document,
            filename: "reviewed.pdf",
            bytes: i64::try_from(bytes.len())?,
            sha256: &sha256_hex(bytes)?,
            timezone: None,
        },
        DocumentFormat::Pdf,
    )
    .await?;
    import_transfer::append(&mut tx, &app.rt.blobs, &access, staged.upload_id, 0, bytes).await?;
    let queued = import_transfer::queue(&mut tx, &app.rt.blobs, &access, staged.upload_id).await?;
    tx.commit().await?;

    let reviewer = Principal::session(app.family.user("alex"), app.family.household_id);
    let mut conn = app.rt.pool.acquire().await?;
    let item = ownhealth_core::review::get_item(&mut conn, queued.proposal_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the proposal is gone"))?;
    let prepared = import_transfer::prepare_approval(&app.rt.pool, &app.rt.blobs, &reviewer, &item, None).await?;
    import_transfer::approve(&mut conn, &app.rt.blobs, &reviewer, prepared).await?;
    Ok(())
}

#[tokio::test]
async fn date_only_manual_match_check_holds_the_archive_lock() -> R {
    let app = app().await?;
    let mut manual = app.rt.pool.begin().await?;
    let observation = lab_observation(&app, "92")?;
    assert!(
        ownhealth_core::dedup::same_manual_observations(&mut manual, &observation, "date", None)
            .await?
            .is_empty()
    );
    let mut approval = app.rt.pool.begin().await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        ownhealth_core::dedup::lock_manual_entry(&mut approval, observation.profile_id, &observation.alias_group),
    )
    .await;
    assert!(
        result.is_err(),
        "Archive approval acquired the lock during a date-only manual save"
    );
    Ok(())
}

#[tokio::test]
async fn pdf_archive_compares_units_as_printed() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-PRINTED-UNIT",
        pages: vec![vec![LabRow::new("Glucosa", "92", "mg%", "")]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let (_, preview) = app.get("alex", &format!("/documents/{id}/archive")).await?;
    assert_eq!(preview["rows"][0]["unit"], "mg%", "{preview}");
    assert_eq!(preview["rows"][0]["outcome"], "conflict", "{preview}");
    Ok(())
}

#[tokio::test]
async fn explicit_midnight_in_an_archive_pdf_has_exact_precision() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026 00:00",
        report_id: "LN-MIDNIGHT",
        pages: vec![vec![LabRow::new("Glucosa", "92", "mg/dL", "")]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["date"], "2026-09-14T00:00:00+00:00", "{preview}");
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"],"key":preview["rows"][0]["key"]}))
        )
        .await?
        .0,
        StatusCode::OK
    );
    assert_eq!(
        app.count("select count(*) from observation where effective_precision = 'exact'")
            .await?,
        1
    );
    assert_eq!(
        app.count("select count(*) from audit_event where action = 'archive_approve' and cardinality(src_ids) = 1")
            .await?,
        1
    );
    Ok(())
}

async fn upload_archive_pdf(app: &App, pdf: &[u8]) -> anyhow::Result<Uuid> {
    let (status, upload) = app
        .upload(
            "alex",
            &[("profile", "alex"), ("archive", "true")],
            &[("synthetic.pdf", pdf)],
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let id = serde_json::from_value(upload["items"][0]["document_id"].clone())?;
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &app.rt.blobs, id, false).await?;
    tx.commit().await?;
    Ok(id)
}

#[tokio::test]
async fn batch_approval_counts_every_pdf_row_with_only_one_citation() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-REPEATED-ROW",
        pages: vec![vec![
            LabRow::new("Glucosa", "92", "mg/dL", ""),
            LabRow::new("Glucosa", "92", "mg/dL", ""),
        ]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(
        preview["rows"].as_array().context("archive rows")?.len(),
        2,
        "{preview}"
    );
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":2}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    assert_eq!(app.count("select count(*) from audit_event where action = 'archive_approve' and rows_out = 2 and cardinality(src_ids) = 1").await?, 1);
    Ok(())
}

/// Re-derivation moves a queued PDF row on with the saved reading it matches (#424). Both carry
/// the derived layer of an older normalizer, here an older analyte group. Rederive derives the
/// saved reading again; the queued row must follow, or it no longer matches and cannot cite it.
#[tokio::test]
async fn rederive_keeps_a_queued_pdf_row_matching_the_reading_it_cites() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    let saved = saved_lab(&app, "92").await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-REDERIVE",
        pages: vec![vec![LabRow::new("Glucosa", "92", "mg/dL", "")]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    // saved rows are immutable: the test bypasses the trigger to plant the older derivation
    let mut tx = app.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set alias_group = 'glucose_legacy' where id = $1")
        .bind(saved)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation,alias_group}', '\"glucose_legacy\"') \
         where document_id = $1 and payload->'archive_pdf' = 'true'::jsonb",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut tx = app.rt.pool.begin().await?;
    let changed = ownhealth_normalize::rederive(&mut tx, Some(app.family.profile("alex")), None).await?;
    tx.commit().await?;
    assert_eq!(changed, 1, "rederive moves the saved reading back to its group");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    Ok(())
}

/// An older worker of the same derivation version moved the saved reading on and left the queued
/// PDF row on the old tables (#424). No saved reading is outdated, so the start must queue the
/// profile for its queued rows, until a worker that derives them again has run it.
#[tokio::test]
async fn a_start_queues_the_rows_an_older_worker_left_on_the_old_tables() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-UPGRADE",
        pages: vec![vec![LabRow::new("Glucosa", "92", "mg/dL", "")]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation,alias_group}', '\"glucose_legacy\"') \
         where document_id = $1 and payload->'archive_pdf' = 'true'::jsonb",
    )
    .bind(id)
    .execute(&app.rt.pool)
    .await?;
    let alex = app.family.profile("alex");
    let key = format!(
        "normalize.rederive:{}:{alex}",
        ownhealth_normalize::derivation_version()
    );
    // the older worker's job: done for this version, without the queued rows
    sqlx::query(
        "insert into job (queue, kind, payload, dedupe_key, state, finished_at, result) \
         values ('core', 'normalize.rederive', $2, $1, 'done', now(), \
         jsonb_build_object('changed', 1, 'derivation_version', $3::text))",
    )
    .bind(&key)
    .bind(json!({"profile_id": alex.to_string()}))
    .bind(ownhealth_normalize::derivation_version())
    .execute(&app.rt.pool)
    .await?;
    let queued = || async {
        let n: i64 = sqlx::query_scalar("select count(*) from job where dedupe_key = $1 and state = 'queued'")
            .bind(&key)
            .fetch_one(&app.rt.pool)
            .await?;
        anyhow::Ok(n)
    };
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_normalize::enqueue_outdated(&mut conn).await?;
    assert_eq!(
        queued().await?,
        1,
        "the start queues the profile for its queued PDF rows"
    );
    // the job runs on this worker: the queued row matches the saved reading again
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
    tx.commit().await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    // done by a worker that derives the queued rows again: a later start queues nothing more
    sqlx::query(
        "update job set state = 'done', finished_at = now(), result = jsonb_build_object('changed', 0, \
         'derivation_version', $2::text, 'archive_rows', 'refreshed', 'pregnancy', 'judged') \
         where dedupe_key = $1 and state = 'queued'",
    )
    .bind(&key)
    .bind(ownhealth_normalize::derivation_version())
    .execute(&app.rt.pool)
    .await?;
    ownhealth_normalize::enqueue_outdated(&mut conn).await?;
    assert_eq!(queued().await?, 0, "a job that refreshed the queued rows is enough");
    Ok(())
}

async fn sidecar_path(app: &App, rows: &[Value]) -> anyhow::Result<String> {
    let (status, sidecar) = sidecar_upload(app, rows).await?;
    assert_eq!(status, StatusCode::OK, "{sidecar}");
    let id = sidecar["items"][0]["document_id"].as_str().context("sidecar id")?;
    Ok(format!("/documents/{id}/archive"))
}

async fn sidecar_preview(app: &App, rows: &[Value]) -> anyhow::Result<Value> {
    let path = sidecar_path(app, rows).await?;
    let (status, preview) = app.get("alex", &path).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    Ok(preview)
}

#[tokio::test]
async fn a_printed_comparator_distinguishes_a_limit_from_a_plain_value() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let row = |value| lab_row(&file["sha256"], value);
    let preview = sidecar_preview(&app, &[row("<92"), row("92")]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "conflict");
    assert_eq!(preview["rows"][0]["matches"][0]["exact"], false);
    assert_eq!(preview["rows"][1]["outcome"], "exact");
    Ok(())
}

#[tokio::test]
async fn disagreeing_printed_and_explicit_comparators_need_review() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let mut row = lab_row(&file["sha256"], ">92");
    row["lab"]["comparator"] = json!("<");
    let preview = sidecar_preview(&app, &[row]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "ambiguous");
    assert_eq!(preview["rows"][0]["matches"][0]["exact"], false);
    Ok(())
}

fn assert_invalid_lines_then_exact(preview: &Value) {
    for index in [0, 1] {
        let row = &preview["rows"][index];
        assert_eq!(row["outcome"], "skipped", "{row}");
        assert_eq!(row["reasons"], json!(["invalid_line"]));
    }
    assert_eq!(preview["rows"][2]["outcome"], "exact");
}

#[tokio::test]
async fn unsupported_local_and_utc_dates_skip_only_the_bad_lines() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let valid = lab_row(&file["sha256"], "92");
    let mut local = valid.clone();
    local["lab"]["date"] = json!("0000-01-01");
    let mut utc = valid.clone();
    utc["lab"]["date"] = json!("0001-01-01");
    utc["lab"]["at"] = json!("0001-01-01T00:30:00+02:00");
    assert_invalid_lines_then_exact(&sidecar_preview(&app, &[local, utc, valid]).await?);
    Ok(())
}

#[tokio::test]
async fn nul_in_an_alias_or_condition_skips_only_the_bad_lines() -> R {
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let valid = lab_row(&file["sha256"], "92");
    let mut alias = valid.clone();
    alias["lab"]["alias_group"] = json!("glucose\0");
    let condition = json!({
        "source":valid["source"], "kind":"condition", "fields":{"text":"Dermatitis\0"}
    });
    assert_invalid_lines_then_exact(&sidecar_preview(&app, &[alias, condition, valid]).await?);
    Ok(())
}

async fn saved_record(app: &App, kind: &str, mut fields: Value) -> anyhow::Result<Uuid> {
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    fields["profile_id"] = json!(app.family.profile("alex"));
    let record = RecordIn::from_json(kind, fields)?;
    let mut tx = app.rt.pool.begin().await?;
    let id = add_record(
        &mut tx,
        &record,
        &SrcRef::New(SrcIn::manual(Some(app.family.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?
    .id;
    tx.commit().await?;
    Ok(id)
}

#[tokio::test]
async fn condition_lookup_ignores_leading_tabs_in_saved_labels() -> R {
    let app = app().await?;
    let fields = json!({"text":"\tDermatitis", "onset":"2026-09-14"});
    let target = saved_record(&app, "condition", fields).await?;
    let (file, _) = original(&app).await?;
    let row = json!({
        "source":{"sha256":file["sha256"], "page":1}, "kind":"condition",
        "fields":{"text":"Dermatitis", "onset":"2026-09-14"}
    });
    let preview = sidecar_preview(&app, &[row]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target));
    Ok(())
}

#[tokio::test]
async fn a_linked_sidecar_stays_linked_as_same_day_readings_accumulate() -> R {
    let app = app().await?;
    // The lower ID remains among the first ten even if all nine later IDs sort before it.
    let target = saved_lab(&app, "92").await?.min(saved_lab(&app, "92").await?);
    let (file, _) = original(&app).await?;
    let path = sidecar_path(&app, &[lab_row(&file["sha256"], "92")]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    let decision = json!({"version":preview["version"], "key":preview["rows"][0]["key"], "target":target});
    assert_eq!(
        app.post("alex", &path, Some(decision)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    for _ in 0..9 {
        saved_lab(&app, "92").await?;
    }
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["outcome"], "linked", "{row}");
    assert_eq!(row["matches"], json!([{"id":target,"exact":true}]));
    assert_eq!(row["matches_truncated"], false);
    assert_eq!(preview["facts"].as_object().context("facts")?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_cited_reading_beyond_the_first_ten_ids_is_shown_first() -> R {
    let app = app().await?;
    let mut ids = Vec::new();
    for _ in 0..11 {
        ids.push(saved_lab(&app, "92").await?);
    }
    let target = ids.into_iter().max().context("last reading")?;
    let (file, _) = original(&app).await?;
    let row = lab_row(&file["sha256"], "92");
    let mut pinned = row.clone();
    pinned["record_id"] = json!(target);
    let path = sidecar_path(&app, &[pinned]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let preview = sidecar_preview(&app, &[row]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "linked");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target));
    Ok(())
}

#[tokio::test]
async fn repeated_allergy_rows_share_bounded_fact_summaries() -> R {
    let app = app().await?;
    let reaction = "x".repeat(10 * 1024);
    for _ in 0..10 {
        saved_record(&app, "allergy", json!({"substance":"Pollen", "reaction_text":reaction})).await?;
    }
    let (file, _) = original(&app).await?;
    let row = json!({
        "source":{"sha256":file["sha256"], "page":1}, "kind":"allergy", "fields":{"substance":"Pollen"}
    });
    let path = sidecar_path(&app, &vec![row; 500]).await?;
    let req = Request::get(path)
        .header(header::COOKIE, app.cookie("alex").await?)
        .body(Body::empty())?;
    let (status, _, body) = app.send_raw(req).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.len() < 1024 * 1024, "preview bytes: {}", body.len());
    let preview: Value = serde_json::from_slice(&body)?;
    let facts = preview["facts"].as_object().context("facts")?;
    assert_eq!(facts.len(), 10);
    for fact in facts.values() {
        assert_eq!(fact["detail"], format!("{}…", "x".repeat(200)));
    }
    let rows = preview["rows"].as_array().context("rows")?;
    assert_eq!(rows.len(), 500);
    for row in rows {
        let matches = row["matches"].as_array().context("matches")?;
        assert_eq!(matches.len(), 10);
        for candidate in matches {
            let id = candidate["id"].as_str().context("id")?;
            assert!(facts.contains_key(id));
            assert_eq!(candidate, &json!({"id":id,"exact":true}));
        }
    }
    Ok(())
}

async fn assert_sidecar_refused_before_storage(archive: bool, bytes: &[u8]) -> R {
    use ownhealth_core::blobs::BlobOwner;
    let app = app().await?;
    let mut fields = vec![("profile", "alex")];
    if archive {
        fields.push(("archive", "true"));
    }
    let (status, response) = app.upload("alex", &fields, &[("notes.jsonl", bytes)]).await?;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{response}");
    let owner = BlobOwner::Profile(app.family.profile("alex"));
    assert!(!app.rt.blobs.exists(owner, &sha256_hex(bytes)?));
    Ok(())
}

#[tokio::test]
async fn header_only_archive_does_not_publish_a_blob() -> R {
    assert_sidecar_refused_before_storage(true, br#"{"schema":"ownhealth.clinical-archive/v1"}"#).await
}

#[tokio::test]
async fn ordinary_sidecar_upload_does_not_publish_a_blob() -> R {
    let row = lab_row(&json!("0".repeat(64)), "92");
    let bytes = format!("{{\"schema\":\"ownhealth.clinical-archive/v1\"}}\n{row}\n");
    assert_sidecar_refused_before_storage(false, bytes.as_bytes()).await
}

fn glucose_report(collected: &str, range: &str) -> Vec<u8> {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected,
        report_id: "LN-ARCHIVE-GLUCOSE",
        pages: vec![vec![LabRow::new("Glucosa", "92", "mg/dL", range)]],
    })
    .0
}

async fn edit_conflicting_glucose(app: &App, edits: Value) -> R {
    saved_lab(app, "103").await?;
    let id = upload_archive_pdf(app, &glucose_report("14/09/2026", "70 - 110")).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "conflict", "{preview}");
    let decision = json!({"version":preview["version"], "key":preview["rows"][0]["key"], "edits":edits});
    assert_eq!(
        app.post("alex", &path, Some(decision)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    Ok(())
}

#[tokio::test]
async fn editing_a_pdf_unit_converts_both_bounds_keeps_printed_evidence_and_preserves_the_printed_range() -> R {
    use ownhealth_normalize::convert;
    use rust_decimal::Decimal;
    let app = app().await?;
    edit_conflicting_glucose(&app, json!({"unit_ucum":"mmol/L", "value_num":"5.1"})).await?;
    let (id, unit, printed_unit, printed_value, printed, low, high): (
        Uuid,
        String,
        String,
        String,
        String,
        Decimal,
        Decimal,
    ) = sqlx::query_as(
        "select id, unit_ucum, printed_unit, printed_value, printed_ref_range, ref_low, ref_high
         from observation where document_id is not null and superseded_at is null",
    )
    .fetch_one(&app.rt.pool)
    .await?;
    assert_eq!(unit, "mmol/L");
    assert_eq!(printed_unit, "mg/dL");
    assert_eq!(printed_value, "92");
    assert_eq!(printed, "70 - 110");
    assert_eq!(Some(low), convert(70.into(), "mg/dL", "mmol/L", "glucose")?);
    assert_eq!(Some(high), convert(110.into(), "mg/dL", "mmol/L", "glucose")?);
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_normalize::rederive(&mut conn, Some(app.family.profile("alex")), None).await?;
    let (after_id, after_unit, after_printed_unit, after_printed_value): (Uuid, String, String, String) =
        sqlx::query_as(
            "select id, unit_ucum, printed_unit, printed_value
             from observation where document_id is not null and superseded_at is null",
        )
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(
        after_id, id,
        "rederive must leave the re-expressed archive row untouched"
    );
    assert_eq!(after_unit, "mmol/L");
    assert_eq!(after_printed_unit, "mg/dL");
    assert_eq!(after_printed_value, "92");
    Ok(())
}

#[tokio::test]
async fn editing_a_pdf_unit_to_an_unconvertible_unit_keeps_printed_evidence_and_clears_bounds() -> R {
    let app = app().await?;
    edit_conflicting_glucose(&app, json!({"unit_ucum":"U/L"})).await?;
    let (id, unit, printed_unit, printed, cleared): (Uuid, String, String, String, bool) = sqlx::query_as(
        "select id, unit_ucum, printed_unit, printed_ref_range, ref_low is null and ref_high is null
         from observation where document_id is not null and superseded_at is null",
    )
    .fetch_one(&app.rt.pool)
    .await?;
    assert_eq!(unit, "U/L");
    assert_eq!(printed_unit, "mg/dL");
    assert_eq!(printed, "70 - 110");
    assert!(cleared);
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_normalize::rederive(&mut conn, Some(app.family.profile("alex")), None).await?;
    let after_id: Uuid =
        sqlx::query_scalar("select id from observation where document_id is not null and superseded_at is null")
            .fetch_one(&app.rt.pool)
            .await?;
    assert_eq!(
        after_id, id,
        "rederive must leave the unconvertible archive row untouched"
    );
    Ok(())
}

#[tokio::test]
async fn accept_archive_pdf_refuses_non_archive_review_item() -> R {
    let app = app().await?;
    store_lab(&app, &lab_observation(&app, "92")?, EffectivePrecision::Date).await?;
    let pdf = glucose_report("14/09/2026 00:00", "70 - 110");
    let (status, upload) = app
        .upload("alex", &[("profile", "alex")], &[("ordinary.pdf", &pdf)])
        .await?;
    assert_eq!(status, StatusCode::OK, "{upload}");
    let doc_id: Uuid = serde_json::from_value(upload["items"][0]["document_id"].clone())?;
    let mut tx = app.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &app.rt.blobs, doc_id, false).await?;
    tx.commit().await?;
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(doc_id)
    .fetch_one(&app.rt.pool)
    .await?;
    let mut tx = app.rt.pool.begin().await?;
    let err = ownhealth_core::review::accept_archive_pdf(&mut tx, item_id, app.family.user("alex"), None, None)
        .await
        .expect_err("accept_archive_pdf must refuse a non-archive review item");
    assert!(
        matches!(err, ownhealth_core::Error::Review(_)),
        "expected Error::Review, got {err:?}"
    );
    tx.rollback().await?;
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item_id)
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(status, "open");
    Ok(())
}

#[tokio::test]
async fn editing_a_pdf_analyte_clears_both_bounds_and_preserves_the_printed_range() -> R {
    let app = app().await?;
    edit_conflicting_glucose(&app, json!({"alias_group":"ldl_c"})).await?;
    let (id, orig_doc, alias, printed, cleared, interp): (Uuid, Option<Uuid>, String, String, bool, Option<String>) =
        sqlx::query_as(
            "select id, document_id, alias_group, printed_ref_range, ref_low is null and ref_high is null, interpretation
             from observation where document_id is not null and superseded_at is null",
        )
        .fetch_one(&app.rt.pool)
        .await?;
    assert!(orig_doc.is_some());
    assert_eq!(alias, "ldl_c");
    assert_eq!(printed, "70 - 110");
    assert!(cleared);
    assert_eq!(interp, None);
    let mut conn = app.rt.pool.acquire().await?;
    ownhealth_normalize::rederive(&mut conn, Some(app.family.profile("alex")), None).await?;
    let (after_id, after_alias, after_loinc, after_interp): (Uuid, String, Option<String>, Option<String>) =
        sqlx::query_as(
            "select id, alias_group, loinc, interpretation from observation where document_id is not null and superseded_at is null",
        )
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(
        after_id, id,
        "rederive must leave the analyte-changed archive row untouched"
    );
    assert_eq!(
        after_alias, "ldl_c",
        "rederive must keep the reviewer's chosen alias_group"
    );
    assert_eq!(after_loinc, None, "rederive must keep the cleared loinc");
    assert_eq!(after_interp, None, "old analyte range must stay inactive on rederive");
    drop(conn);

    // M2: value correction via HTTP must preserve the reviewer's chosen alias_group, cleared loinc,
    // and inactive bounds (never re-deriving glucose/2345-7 from printed_name).
    let (status, body) = app
        .post(
            "alex",
            "/profiles/alex/manual-observations",
            Some(json!({
                "name": "Glucosa",
                "value": "95",
                "unit": "mg/dL",
                "effective_at": "2026-09-14T00:00:00Z",
                "corrects": id,
                "reason": "typo"
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    type ArchiveObsRow = (
        Uuid,
        String,
        Option<String>,
        Option<rust_decimal::Decimal>,
        Option<Uuid>,
        bool,
        Option<String>,
    );
    let (http_id, http_alias, http_loinc, http_val, http_doc, http_cleared, http_interp): ArchiveObsRow =
        sqlx::query_as(
            "select id, alias_group, loinc, value_num, document_id, ref_low is null and ref_high is null, interpretation
             from observation where document_id is not null and superseded_at is null",
        )
        .fetch_one(&app.rt.pool)
        .await?;
    assert_ne!(http_id, id);
    assert_eq!(http_alias, "ldl_c", "HTTP value fix must keep alias_group=ldl_c");
    assert_eq!(http_loinc, None, "HTTP value fix must keep cleared loinc");
    assert_eq!(http_val, Some(rust_decimal::Decimal::from(95)));
    assert_eq!(http_doc, orig_doc, "HTTP value fix must stay on the original document");
    assert!(http_cleared, "HTTP value fix must keep cleared bounds");
    assert_eq!(http_interp, None, "HTTP value fix must keep inactive range");

    // M2: value correction via MCP must also preserve alias_group, cleared loinc, and inactive bounds.
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;
    ownhealth_mcp::register();
    let pid = app.family.profile("alex");
    let uid = app.family.user("alex");
    let token = {
        let mut c = app.rt.pool.acquire().await?;
        ownhealth_auth::tokens::create_token(
            &mut c,
            &ownhealth_auth::tokens::TokenIn {
                user_id: uid,
                label: "Claude Code · test",
                profile_ids: vec![pid],
                scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
                default_profile: None,
                days: 90,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?
        .plaintext
    };
    let call_mcp = |name: &'static str, args: Value| {
        let rt = app.rt.clone();
        let token = token.clone();
        async move {
            let payload = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": name, "arguments": args,
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            });
            let req = Request::post("/mcp")
                .header("host", "127.0.0.1:8080")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "tools/call")
                .header("mcp-name", name)
                .body(Body::from(payload.to_string()))?;
            let res = ownhealth_mcp::router(rt).oneshot(req).await?;
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
            let body: Value = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(
                status == StatusCode::OK && body["result"]["isError"] == json!(false),
                "{name}: {status} {body}"
            );
            Ok::<Value, anyhow::Error>(body["result"]["structuredContent"].clone())
        }
    };
    let listed = call_mcp(
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": http_id}),
    )
    .await?;
    let queued = call_mcp(
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": http_id, "version": listed["data"]["records"][0]["version"]},
            "reason": "value typo",
            "fields": {"value": "96", "unit": "mg/dL"}
        }),
    )
    .await?;
    let proposal = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = app
        .post("alex", &format!("/review/{proposal}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    let (mcp_id, mcp_alias, mcp_loinc, mcp_val, mcp_doc, mcp_cleared, mcp_interp): ArchiveObsRow = sqlx::query_as(
        "select id, alias_group, loinc, value_num, document_id, ref_low is null and ref_high is null, interpretation
         from observation where document_id is not null and superseded_at is null",
    )
    .fetch_one(&app.rt.pool)
    .await?;
    assert_ne!(mcp_id, http_id);
    assert_eq!(mcp_alias, "ldl_c", "MCP value fix must keep alias_group=ldl_c");
    assert_eq!(mcp_loinc, None, "MCP value fix must keep cleared loinc");
    assert_eq!(mcp_val, Some(rust_decimal::Decimal::from(96)));
    assert_eq!(mcp_doc, http_doc);
    assert!(mcp_cleared, "MCP value fix must keep cleared bounds");
    assert_eq!(mcp_interp, None, "MCP value fix must keep inactive range");

    // O1 / CR 4944597997: renaming the ldl_c row with its retained inactive glucose range must
    // keep the range inactive (never re-activate an evidence-only range on an identity change).
    let (rename_status, rename_body) = app
        .post(
            "alex",
            "/profiles/alex/manual-observations",
            Some(json!({
                "name": "Glucose",
                "value": "200",
                "unit": "mg/dL",
                "effective_at": "2026-09-14T00:00:00Z",
                "corrects": mcp_id,
                "reason": "rename back to Glucose"
            })),
        )
        .await?;
    assert_eq!(rename_status, StatusCode::CREATED, "{rename_body}");
    let (renamed_cleared, renamed_interp, renamed_basis): (
        bool,
        Option<String>,
        Option<sqlx::types::Json<ownhealth_core::observations::RefBasis>>,
    ) = sqlx::query_as(
        "select ref_low is null and ref_high is null, interpretation, ref_basis
         from observation where document_id is not null and superseded_at is null",
    )
    .fetch_one(&app.rt.pool)
    .await?;
    assert!(renamed_cleared, "rename must keep cleared bounds");
    assert_eq!(
        renamed_interp, None,
        "rename must not re-activate inactive glucose range"
    );
    assert!(
        renamed_basis.as_ref().is_some_and(|b| b.inactive),
        "rename must keep ref_basis.inactive = true"
    );

    let mut conn = app.rt.pool.acquire().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?,
        0,
        "rederive must be a fixpoint after HTTP, MCP, and rename fixes"
    );
    Ok(())
}

#[tokio::test]
async fn a_pdf_clock_with_a_non_utc_offset_is_previewed_and_saved_as_a_date() -> R {
    let app = app().await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026 00:00 +02:00", "")).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["date"], "2026-09-14", "{row}");
    let decision = json!({"version":preview["version"], "key":row["key"]});
    assert_eq!(
        app.post("alex", &path, Some(decision)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(
        app.count(
            "select count(*) from observation where effective_precision = 'date' and effective_date = '2026-09-14'"
        )
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn ordinary_pdf_midnight_only_auto_links_a_saved_exact_midnight() -> R {
    for precision in [EffectivePrecision::Exact, EffectivePrecision::Date] {
        let app = app().await?;
        store_lab(&app, &lab_observation(&app, "92")?, precision).await?;
        let pdf = glucose_report("14/09/2026 00:00", "70 - 110");
        let (status, upload) = app
            .upload("alex", &[("profile", "alex")], &[("ordinary.pdf", &pdf)])
            .await?;
        assert_eq!(status, StatusCode::OK, "{upload}");
        let id = serde_json::from_value(upload["items"][0]["document_id"].clone())?;
        let mut tx = app.rt.pool.begin().await?;
        let summary = ownhealth_ingest_pdf::import_pdf(&mut tx, &app.rt.blobs, id, false).await?;
        tx.commit().await?;
        let links = app.count("select count(*) from observation_link").await?;
        let reviews = app
            .count("select count(*) from review_item where kind = 'candidate_row' and status = 'open'")
            .await?;
        if precision == EffectivePrecision::Exact {
            assert_eq!((links, reviews), (1, 0), "{}", summary.to_value());
        } else {
            assert_eq!((links, reviews), (0, 1), "{}", summary.to_value());
            assert_eq!(summary.reasons.get("collection_time_unknown"), Some(&1));
        }
        assert_eq!(app.count("select count(*) from observation").await?, 1);
    }
    Ok(())
}

/// A citation locks the rows it cites with its kind's own fixed statement, which the review lock guard
/// reads in full; each statement reads that kind's own table.
#[test]
fn each_record_kind_locks_its_own_table_with_a_fixed_statement() {
    for kind in ownhealth_core::archive::RECORD_KINDS.iter().copied() {
        let sql = kind.lock_current_sql();
        let from = format!(" from {} where profile_id = $1", kind.table());
        assert!(sql.contains(&from), "{kind:?}: {sql}");
        assert_eq!(sql.matches(" from ").count(), 1, "{kind:?}: {sql}");
    }
}

#[tokio::test]
async fn a_target_without_a_row_key_is_refused_before_any_approval() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let path = format!(
        "/documents/{}/archive",
        file["document_id"].as_str().context("document id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    let (status, body) = app
        .post(
            "alex",
            &path,
            Some(json!({"version":preview["version"], "target":target})),
        )
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        app.count("select count(*) from audit_event where action = 'archive_approve'")
            .await?,
        0
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_pdf_clock_in_another_zone_needs_an_individual_link_to_a_date_only_reading() -> R {
    let app = app().await?;
    let target = saved_lab(&app, "92").await?;
    let id = upload_archive_pdf(&app, &glucose_report("14/09/2026 08:15 +02:00", "")).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["outcome"], "ambiguous", "{row}");
    assert_eq!(row["matches"], json!([{"id":target,"exact":true}]), "{row}");
    assert!(
        row["reasons"]
            .as_array()
            .context("reasons")?
            .contains(&json!("clock_not_kept")),
        "{row}"
    );
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":0}))
    );
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"], "key":row["key"], "target":target}))
        )
        .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    Ok(())
}

#[tokio::test]
async fn pdf_clock_seconds_are_kept_and_read_before_the_zone() -> R {
    for (collected, date) in [
        ("14/09/2026 08:15:30", "2026-09-14T08:15:30+00:00"),
        ("14/09/2026 08:15:30 +02:00", "2026-09-14"),
    ] {
        let app = app().await?;
        let id = upload_archive_pdf(&app, &glucose_report(collected, "")).await?;
        let (_, preview) = app.get("alex", &format!("/documents/{id}/archive")).await?;
        assert_eq!(preview["rows"][0]["date"], date, "{collected}: {preview}");
    }
    Ok(())
}

#[tokio::test]
async fn an_undated_pdf_reading_cannot_be_edited_or_saved_on_the_import_day() -> R {
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let id = upload_archive_pdf(&app, &glucose_report("", "70 - 110")).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    let row = &preview["rows"][0];
    assert!(
        row["reasons"]
            .as_array()
            .context("reasons")?
            .contains(&json!("date_invalid")),
        "{row}"
    );
    assert_eq!(row["outcome"], "skipped", "{row}");
    assert_eq!(row["can_edit"], false, "{row}");
    let decision = json!({"version":preview["version"], "key":row["key"], "edits":{"value_num":"94"}});
    assert_eq!(app.post("alex", &path, Some(decision)).await?.0, StatusCode::CONFLICT);
    assert_eq!(
        app.count("select count(*) from observation where document_id is not null")
            .await?,
        0
    );
    Ok(())
}

/// #648: the archive skips a row without a date. An answer about the date order can give it one, and then it is offered
/// like any other row.
#[tokio::test]
async fn an_undated_archive_row_is_offered_once_an_answer_dates_it() -> R {
    let app = app().await?;
    saved_lab(&app, "103").await?;
    let id = upload_archive_pdf(&app, &glucose_report("", "70 - 110")).await?;
    let read = |day: Option<&str>| json!({"birth": null, "collected": day, "reported": null});
    sqlx::query("update document set flags = flags || $2 where id = $1")
        .bind(id)
        .bind(json!({"date_order": {
            "printed": read(Some("14/09/2026")), "short_year": false, "unclear": true,
            "read_as": "month_first", "chosen": null,
            "readings": {"day_first": read(Some("2026-09-14")), "month_first": read(None)},
        }}))
        .execute(&app.rt.pool)
        .await?;
    let path = format!("/documents/{id}/archive");
    let first_row = async || -> anyhow::Result<Value> { Ok(app.get("alex", &path).await?.1["rows"][0].clone()) };
    let row = first_row().await?;
    assert_eq!(
        (&row["outcome"], &row["can_edit"]),
        (&json!("skipped"), &json!(false)),
        "{row}"
    );
    // `14/09/2026` reads day first only: month first leaves the row without a date
    for (order, offered) in [("day_first", true), ("month_first", false), ("day_first", true)] {
        let body = json!({"document_id": id, "order": order});
        let (status, answer) = app.post("alex", "/review/date-order", Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let row = first_row().await?;
        assert_eq!(row["outcome"] != "skipped", offered, "{order}: {row}");
        assert_eq!(row["can_edit"], json!(offered), "{order}: {row}");
        if offered {
            assert_eq!(row["date"], "2026-09-14", "{row}");
        }
    }
    // an earlier version of the app dated the row and left its timing as the import wrote it
    sqlx::query(
        "update review_item set payload = payload || '{\"archive_timing\": \"undated\"}' where document_id = $1",
    )
    .bind(id)
    .execute(&app.rt.pool)
    .await?;
    let row = first_row().await?;
    assert_ne!(row["outcome"], "skipped", "{row}");
    assert_eq!(
        (&row["can_edit"], &row["date"]),
        (&json!(true), &json!("2026-09-14")),
        "{row}"
    );
    // the import had dated the row: an order that reads no day takes the date away, and the timing with it
    sqlx::query("update review_item set payload = payload || '{\"archive_timing\": \"date\"}' where document_id = $1")
        .bind(id)
        .execute(&app.rt.pool)
        .await?;
    let body = json!({"document_id": id, "order": "month_first"});
    let (status, answer) = app.post("alex", "/review/date-order", Some(body)).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let row = first_row().await?;
    assert_eq!(
        (&row["outcome"], &row["can_edit"]),
        (&json!("skipped"), &json!(false)),
        "{row}"
    );
    Ok(())
}

/// #648: an earlier version of the app dated the row and left its timing at `undated`. The report can have printed a
/// clock in another zone, so the row says that its clock is not kept, and it joins a saved result of that day only when
/// a person links the two.
#[tokio::test]
async fn an_archive_row_that_an_earlier_version_dated_is_linked_only_by_a_person() -> R {
    for dated in [
        "update review_item set payload = payload || '{\"archive_timing\": \"undated\"}' where document_id = $1",
        "update review_item set payload = (payload - 'effective_precision') || '{\"archive_timing\": \"undated\"}' \
         where document_id = $1",
    ] {
        let app = app().await?;
        let target = saved_lab(&app, "92").await?;
        let (file, _) = original(&app).await?;
        let id: Uuid = serde_json::from_value(file["document_id"].clone())?;
        let path = format!("/documents/{id}/archive");
        // control: the row as the import dated it is that saved result
        let (_, preview) = app.get("alex", &path).await?;
        assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
        let changed = sqlx::query(dated).bind(id).execute(&app.rt.pool).await?;
        assert_ne!(changed.rows_affected(), 0);

        let (_, preview) = app.get("alex", &path).await?;
        let row = &preview["rows"][0];
        assert_eq!(row["outcome"], "ambiguous", "{row}");
        assert_eq!(row["matches"], json!([{"id": target, "exact": true}]), "{row}");
        assert!(
            row["reasons"]
                .as_array()
                .context("reasons")?
                .contains(&json!("clock_not_kept")),
            "{row}"
        );
        let approve = async |body: Value| app.post("alex", &path, Some(body)).await;
        assert_eq!(
            approve(json!({"version": preview["version"]})).await?,
            (StatusCode::OK, json!({"accepted": 0}))
        );
        assert_eq!(
            approve(json!({"version": preview["version"], "key": row["key"], "target": target})).await?,
            (StatusCode::OK, json!({"accepted": 1}))
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_edit_that_still_exceeds_the_printed_range_keeps_the_printed_critical_flag() -> R {
    for (value, interpretation) in [("310", "HH"), ("100", "N")] {
        let app = app().await?;
        saved_lab(&app, "103").await?;
        let id = upload_archive_pdf(&app, &glucose_report("14/09/2026", "70 - 110")).await?;
        // The demo PDF has no flag header, so its flag column is not read: give the queued row the
        // print a lab with a critical flag makes, a value of 300 marked HH above 70 - 110.
        sqlx::query(
            "update review_item set payload = jsonb_set(jsonb_set(jsonb_set(jsonb_set(payload,
               '{observation,printed_value}', '\"300\"'), '{observation,value_num}', '\"300\"'),
               '{observation,printed_flag}', '\"HH\"'), '{observation,interpretation}', '\"HH\"')
             where document_id = $1 and kind = 'candidate_row'",
        )
        .bind(id)
        .execute(&app.rt.pool)
        .await?;
        let path = format!("/documents/{id}/archive");
        let (_, preview) = app.get("alex", &path).await?;
        let row = &preview["rows"][0];
        assert_eq!(row["can_edit"], true, "{row}");
        let decision = json!({"version":preview["version"], "key":row["key"], "edits":{"value_num":value}});
        assert_eq!(
            app.post("alex", &path, Some(decision)).await?,
            (StatusCode::OK, json!({"accepted":1}))
        );
        let saved: Option<String> =
            sqlx::query_scalar("select interpretation from observation where document_id is not null")
                .fetch_one(&app.rt.pool)
                .await?;
        assert_eq!(saved.as_deref(), Some(interpretation), "{value}");
    }
    Ok(())
}

#[tokio::test]
async fn accepted_facts_show_the_saved_reading_beside_the_print() -> R {
    let app = app().await?;
    edit_conflicting_glucose(&app, json!({"value_num":"94"})).await?;
    let doc: Uuid = sqlx::query_scalar("select document_id from observation where document_id is not null")
        .fetch_one(&app.rt.pool)
        .await?;
    let (_, facts) = app.get("alex", &format!("/documents/{doc}/facts")).await?;
    let fact = &facts["facts"][0];
    assert_eq!(
        (&fact["value"], &fact["saved_value"], &fact["saved_unit"]),
        (&json!("92"), &json!("94"), &json!("mg/dL")),
        "{facts}"
    );
    Ok(())
}

#[tokio::test]
async fn repeated_rows_on_distinct_pages_read_each_saved_record_once_and_keep_page_citations() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::archive::{ComparisonInput, RecordKind, compare_many};
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    let target = saved_record(&app, "allergy", json!({"substance":"Pollen"})).await?;
    let page = || vec![LabRow::new("Glucosa", "92", "mg/dL", "")];
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-PAGES",
        pages: vec![page(), page(), page()],
    });
    let doc = upload_archive_pdf(&app, &pdf).await?;
    let sha = sha256_hex(&pdf)?;
    let row = |page: i32| {
        json!({
            "source":{"sha256":sha, "page":page}, "kind":"allergy", "fields":{"substance":"Pollen"}
        })
    };
    let path = sidecar_path(&app, &[row(1), row(2), row(3)]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    let decision = json!({"version":preview["version"], "key":preview["rows"][0]["key"], "target":target});
    assert_eq!(
        app.post("alex", &path, Some(decision)).await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let (_, preview) = app.get("alex", &path).await?;
    let outcomes: Vec<_> = (0..3).map(|index| preview["rows"][index]["outcome"].clone()).collect();
    assert_eq!(
        outcomes,
        [json!("linked"), json!("ambiguous"), json!("ambiguous")],
        "{preview}"
    );

    let mut conn = app.rt.pool.acquire().await?;
    let principal = Principal::session(app.family.user("alex"), app.family.household_id);
    let perm = effective_permission(&mut conn, &principal, app.family.profile("alex")).await?;
    let fields = json!({"substance":"Pollen"});
    let fields = fields.as_object().context("fields")?;
    let inputs: Vec<_> = (1..=3)
        .map(|page| ComparisonInput {
            kind: RecordKind::Allergy,
            lab: None,
            provider: None,
            fields: Some(fields),
            record_id: None,
            source: Some((doc, page)),
        })
        .collect();
    let compared = compare_many(&mut conn, &perm, &inputs).await?;
    assert_eq!(compared.records_read, 1);
    let linked: Vec<_> = compared.rows.iter().map(|row| row.matches[0].linked).collect();
    assert_eq!(linked, [true, false, false]);
    Ok(())
}

#[tokio::test]
async fn readings_of_another_date_do_not_fill_the_candidate_list() -> R {
    let app = app().await?;
    let mut day_before = lab_observation(&app, "92")?;
    day_before.effective_at = "2026-09-13T00:00:00Z".parse()?;
    for _ in 0..10 {
        store_lab(&app, &day_before, EffectivePrecision::Date).await?;
    }
    let target = saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let preview = sidecar_preview(&app, &[lab_row(&file["sha256"], "92")]).await?;
    let row = &preview["rows"][0];
    assert_eq!(row["outcome"], "exact", "{row}");
    assert_eq!(row["matches_truncated"], false, "{row}");
    assert_eq!(row["matches"], json!([{"id":target,"exact":true}]));
    Ok(())
}

#[tokio::test]
async fn a_sidecar_reads_its_unit_through_the_analytes_loinc_code() -> R {
    let app = app().await?;
    // A PDF import of CA 125 saves the printed U/mL as [arb'U]/mL, the unit its LOINC code counts in.
    let mut obs = lab_observation(&app, "35")?;
    obs.alias_group = "ca125".into();
    obs.printed_name = "CA 125".into();
    obs.printed_unit = Some("U/mL".into());
    obs.unit_ucum = Some("[arb'U]/mL".into());
    let target = store_lab(&app, &obs, EffectivePrecision::Date).await?;
    let (file, _) = original(&app).await?;
    let mut row = lab_row(&file["sha256"], "35");
    row["lab"]["alias_group"] = json!("ca125");
    row["lab"]["name"] = json!("CA 125");
    row["lab"]["unit"] = json!("U/mL");
    let mut other_print = row.clone();
    other_print["lab"]["unit"] = json!("[arb'U]/mL");
    let preview = sidecar_preview(&app, &[row, other_print]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(preview["rows"][0]["matches"], json!([{"id":target,"exact":true}]));
    // The printed unit still has to be the saved print.
    assert_eq!(preview["rows"][1]["outcome"], "conflict", "{preview}");
    Ok(())
}

#[tokio::test]
async fn accepted_facts_keep_the_saved_comparator_and_no_other_pages_print() -> R {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let app = app().await?;
    // The first report printed <75; the saved reading is <70.
    let mut obs = lab_observation(&app, "70")?;
    obs.printed_value = "<75".into();
    obs.value_cmp = Some("<".into());
    store_lab(&app, &obs, EffectivePrecision::Date).await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-CORROBORATES",
        pages: vec![vec![LabRow::new("Glucosa", "<70", "mg/dL", "")]],
    });
    let id = upload_archive_pdf(&app, &pdf).await?;
    let path = format!("/documents/{id}/archive");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    // The match summary shows the reading the record saved, not the <75 its own page printed.
    let saved = &preview["facts"][preview["rows"][0]["matches"][0]["id"]
        .as_str()
        .context("matched record id")?];
    assert_eq!(
        (&saved["value"], &saved["unit"]),
        (&json!("<70"), &json!("mg/dL")),
        "{preview}"
    );
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    let (_, facts) = app.get("alex", &format!("/documents/{id}/facts")).await?;
    let fact = &facts["facts"][0];
    assert_eq!(
        (
            &fact["value"],
            &fact["saved_cmp"],
            &fact["saved_value"],
            &fact["saved_unit"]
        ),
        (&Value::Null, &json!("<"), &json!("70"), &json!("mg/dL")),
        "{facts}"
    );
    Ok(())
}

#[tokio::test]
async fn batch_approval_rechecks_an_exact_match_after_waiting_for_a_manual_entry() -> R {
    use std::time::Duration;
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let (file, _) = original(&app).await?;
    let path = format!(
        "/documents/{}/archive",
        file["document_id"].as_str().context("uploaded document id")?
    );
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    let mut blocker = app.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut blocker, app.family.profile("alex"), "glucose").await?;
    let (result, inserted) = tokio::join!(
        app.post("alex", &path, Some(json!({"version":preview["version"]}))),
        async {
            let wait = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select 1 from pg_locks waiting join pg_locks held using (database, classid, objid, objsubid)
                         where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                         and held.pid = pg_backend_pid() and not waiting.granted)",
                    ).fetch_one(&mut *blocker).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await;
            let result = if matches!(wait, Ok(Ok(()))) {
                saved_lab(&app, "92").await.map(|_| ())
            } else {
                anyhow::bail!("Batch approval did not wait for the manual entry lock");
            };
            blocker.commit().await?;
            result
        }
    );
    inserted?;
    assert_eq!(result?.0, StatusCode::CONFLICT);
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    Ok(())
}

#[tokio::test]
async fn batch_approval_rechecks_an_exact_record_saved_while_it_waited() -> R {
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    use std::time::Duration;
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let add_condition = || async {
        let condition = RecordIn::from_json(
            "condition",
            json!({"profile_id": app.family.profile("alex"), "text": "Dermatitis", "onset": "2026-09-14"}),
        )?;
        let mut tx = app.rt.pool.begin().await?;
        add_record(
            &mut tx,
            &condition,
            &SrcRef::New(SrcIn::manual(Some(app.family.user("alex")))),
            RecordOptions::new("person"),
        )
        .await?;
        tx.commit().await?;
        anyhow::Ok(())
    };
    add_condition().await?;
    let (file, _) = original(&app).await?;
    let condition = json!({
        "kind":"condition", "source":{"sha256": file["sha256"], "page":1},
        "fields":{"text":"Dermatitis", "onset":"2026-09-14"}
    });
    let path = sidecar_path(&app, &[lab_row(&file["sha256"], "92"), condition]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(preview["rows"][1]["outcome"], "exact", "{preview}");
    // The batch waits for the lab row's turn; a second identical condition is saved meanwhile.
    let mut blocker = app.rt.pool.begin().await?;
    ownhealth_core::dedup::lock_manual_entry(&mut blocker, app.family.profile("alex"), "glucose").await?;
    let (result, inserted) = tokio::join!(
        app.post("alex", &path, Some(json!({"version":preview["version"]}))),
        async {
            let wait = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select 1 from pg_locks waiting join pg_locks held using (database, classid, objid, objsubid)
                         where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                         and held.pid = pg_backend_pid() and not waiting.granted)",
                    ).fetch_one(&mut *blocker).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await;
            let result = if matches!(wait, Ok(Ok(()))) {
                add_condition().await
            } else {
                anyhow::bail!("Batch approval did not wait for the manual entry lock");
            };
            blocker.commit().await?;
            result
        }
    );
    inserted?;
    assert_eq!(result?.0, StatusCode::CONFLICT);
    assert_eq!(app.count("select count(*) from corroborated_fact").await?, 0);
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    Ok(())
}

#[tokio::test]
async fn batch_approval_waits_for_a_record_writer_and_sees_the_record_it_saved() -> R {
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    use std::time::Duration;
    let app = app().await?;
    saved_lab(&app, "92").await?;
    let condition = RecordIn::from_json(
        "condition",
        json!({"profile_id": app.family.profile("alex"), "text": "Dermatitis", "onset": "2026-09-14"}),
    )?;
    let manual = || SrcRef::New(SrcIn::manual(Some(app.family.user("alex"))));
    add_record(
        &mut *app.rt.pool.acquire().await?,
        &condition,
        &manual(),
        RecordOptions::new("person"),
    )
    .await?;
    let (file, _) = original(&app).await?;
    let row = json!({
        "kind":"condition", "source":{"sha256": file["sha256"], "page":1},
        "fields":{"text":"Dermatitis", "onset":"2026-09-14"}
    });
    let path = sidecar_path(&app, &[lab_row(&file["sha256"], "92"), row]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][1]["outcome"], "exact", "{preview}");
    // A second identical condition is saved and not yet committed: its writer holds the profile's
    // condition writer lock, so the batch's recheck waits for it and then sees two matches.
    let mut writer = app.rt.pool.begin().await?;
    add_record(&mut writer, &condition, &manual(), RecordOptions::new("person")).await?;
    let (result, committed) = tokio::join!(
        app.post("alex", &path, Some(json!({"version":preview["version"]}))),
        async {
            let wait = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select 1 from pg_locks waiting join pg_locks held using (database, classid, objid, objsubid)
                         where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                         and held.pid = pg_backend_pid() and not waiting.granted)",
                    ).fetch_one(&mut *writer).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await;
            writer.commit().await?;
            anyhow::ensure!(
                matches!(wait, Ok(Ok(()))),
                "Batch approval did not wait for the record writer"
            );
            anyhow::Ok(())
        }
    );
    committed?;
    assert_eq!(result?.0, StatusCode::CONFLICT);
    assert_eq!(app.count("select count(*) from corroborated_fact").await?, 0);
    assert_eq!(app.count("select count(*) from observation_link").await?, 0);
    Ok(())
}

/// Wait until a backend of this database waits for a lock of one of `events` (`pg_stat_activity`
/// names a row lock `transactionid` or `tuple`, an advisory lock `advisory`), `pid` alone when given.
async fn lock_wait(pool: &sqlx::PgPool, pid: Option<i32>, events: &[&str]) -> anyhow::Result<()> {
    use std::time::Duration;
    let events: Vec<String> = events.iter().map(|event| (*event).to_owned()).collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and pid <> pg_backend_pid() and ($1::int is null or pid = $1) \
                 and wait_event_type = 'Lock' and wait_event = any($2))",
            )
            .bind(pid)
            .bind(&events)
            .fetch_one(pool)
            .await?;
            if waiting {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("no backend waited for the lock")?
}

#[tokio::test]
async fn a_correction_waits_for_a_batch_that_holds_the_record_writer_lock() -> R {
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
    let app = app().await?;
    let lab = saved_lab(&app, "92").await?;
    let condition = RecordIn::from_json(
        "condition",
        json!({"profile_id": app.family.profile("alex"), "text": "Dermatitis", "onset": "2026-09-14"}),
    )?;
    let manual = || SrcRef::New(SrcIn::manual(Some(app.family.user("alex"))));
    let saved = add_record(
        &mut *app.rt.pool.acquire().await?,
        &condition,
        &manual(),
        RecordOptions::new("person"),
    )
    .await?;
    let (file, _) = original(&app).await?;
    let row = json!({
        "kind":"condition", "source":{"sha256": file["sha256"], "page":1},
        "fields":{"text":"Dermatitis", "onset":"2026-09-14"}
    });
    let path = sidecar_path(&app, &[lab_row(&file["sha256"], "92"), row]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    assert_eq!(preview["rows"][1]["outcome"], "exact", "{preview}");
    // The gate holds the lab row, the first record the batch links: the batch takes the condition
    // writer lock in its recheck, then stops at the lab row before it reaches the condition row.
    let mut gate = app.rt.pool.begin().await?;
    sqlx::query("select 1 from observation where id = $1 for update")
        .bind(lab)
        .execute(&mut *gate)
        .await?;
    let corrected = RecordIn::from_json(
        "condition",
        json!({"profile_id": app.family.profile("alex"), "text": "Contact dermatitis", "onset": "2026-09-14"}),
    )?;
    let mut correction = app.rt.pool.begin().await?;
    let correction_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *correction)
        .await?;
    let (batch, corrected, released) = tokio::join!(
        app.post("alex", &path, Some(json!({"version":preview["version"]}))),
        async {
            // Started once the batch holds the writer lock. Taking the condition row first, it would
            // then wait for that lock while the batch waits for the row: a deadlock the server ends
            // by aborting one of them. Taking the writer lock first, it waits for the batch alone.
            lock_wait(&app.rt.pool, None, &["transactionid", "tuple"]).await?;
            let committed =
                supersede_record(&mut correction, saved.id, &corrected, &manual(), "person", "corrected").await?;
            correction.commit().await?;
            anyhow::Ok(committed)
        },
        async {
            lock_wait(&app.rt.pool, None, &["transactionid", "tuple"]).await?;
            lock_wait(&app.rt.pool, Some(correction_pid), &["advisory"]).await?;
            gate.rollback().await?;
            anyhow::Ok(())
        }
    );
    released?;
    let corrected = corrected.context("the correction")?;
    assert_eq!(batch?, (StatusCode::OK, json!({"accepted":2})));
    assert_eq!(
        app.count("select count(*) from archive_record_source where record_kind = 'condition'")
            .await?,
        1
    );
    let superseded: String = sqlx::query_scalar("select status from condition where id = $1")
        .bind(saved.id)
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(superseded, "superseded");
    let current: String = sqlx::query_scalar("select status from condition where id = $1")
        .bind(corrected.id)
        .fetch_one(&app.rt.pool)
        .await?;
    assert_eq!(current, "current");
    Ok(())
}

/// A kind of record that keeps its versions, with the values of one record of it (issue 626).
struct Versioned {
    kind: &'static str,
    table: &'static str,
    /// Its collection, and one record's `correct` route below it.
    path: &'static str,
    label: (&'static str, &'static str),
    date: (&'static str, &'static str),
    /// What the agent proposes to change.
    proposed: (&'static str, &'static str),
}

const VERSIONED: [Versioned; 3] = [
    Versioned {
        kind: "appointment",
        table: "appointment",
        path: "/profiles/alex/appointments",
        label: ("title", "Synthetic review"),
        date: ("starts_at", "2027-02-12T10:30:00Z"),
        proposed: ("location", "Room 2"),
    },
    Versioned {
        kind: "supplement_plan",
        table: "supplement_plan",
        path: "/profiles/alex/supplement-plans",
        label: ("name", "Omega-3"),
        date: ("starts_on", "2027-01-15"),
        proposed: ("dose_text", "500 mg"),
    },
    Versioned {
        kind: "condition",
        table: "condition",
        path: "/profiles/alex/records/condition",
        label: ("text", "Dermatitis"),
        date: ("onset", "2026-09-14"),
        proposed: ("text", "Contact dermatitis"),
    },
];

impl Versioned {
    /// The record as a person types it, `extra` on top.
    fn typed(&self, extra: Value) -> Value {
        let mut body = json!({ self.label.0: self.label.1, self.date.0: self.date.1 });
        if self.kind == "supplement_plan" {
            body["decision"] = json!("planned");
        }
        for (key, value) in extra.as_object().into_iter().flatten() {
            body[key] = value.clone();
        }
        body
    }

    async fn add(&self, app: &App) -> anyhow::Result<Uuid> {
        let (status, saved) = app.post("alex", self.path, Some(self.typed(json!({})))).await?;
        anyhow::ensure!(status == StatusCode::CREATED, "{}: {status} {saved}", self.kind);
        Ok(serde_json::from_value(saved["id"].clone())?)
    }

    async fn status(&self, app: &App, id: Uuid) -> anyhow::Result<String> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select status from {} where id = $1",
            self.table
        )))
        .bind(id)
        .fetch_one(&app.rt.pool)
        .await?)
    }

    /// An agent's change of the one record of this kind, queued for review.
    async fn propose(&self, app: &App) -> anyhow::Result<String> {
        let token = app.pat().await?;
        let listed = call_mcp(
            app,
            &token,
            "list_records",
            json!({"profile": "alex", "kind": self.kind}),
        )
        .await?;
        let rows = listed["data"]["records"].as_array().context("records")?;
        anyhow::ensure!(rows.len() == 1, "{}: {listed}", self.kind);
        let queued = call_mcp(
            app,
            &token,
            "propose_change",
            json!({
                "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": self.kind, "op": "correct",
                "target": {"id": rows[0]["id"], "version": rows[0]["version"]},
                "reason": "synthetic", "fields": { self.proposed.0: self.proposed.1 },
            }),
        )
        .await?;
        let proposal = queued["data"]["proposal_id"].as_str();
        Ok(proposal.with_context(|| format!("{}: {queued}", self.kind))?.to_owned())
    }
}

/// One MCP tool call that has to succeed: its structured answer.
async fn call_mcp(app: &App, token: &str, name: &str, args: Value) -> anyhow::Result<Value> {
    use tower::ServiceExt;
    ownhealth_mcp::register();
    let payload = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": name, "arguments": args,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .body(Body::from(payload.to_string()))?;
    let res = ownhealth_mcp::router(app.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        status == StatusCode::OK && body["result"]["isError"] == json!(false),
        "{name}: {status} {body}"
    );
    Ok(body["result"]["structuredContent"].clone())
}

/// Wait until `count` backends of this database wait for a lock at the same time.
/// A commit that queues a job sends a notification, and the server makes such commits of all its databases take
/// turns. That short wait has the event `object` and is not a wait for a row, so it does not count.
async fn lock_waits(pool: &sqlx::PgPool, count: i64) -> anyhow::Result<()> {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and pid <> pg_backend_pid() and wait_event_type = 'Lock' and wait_event <> 'object'",
            )
            .fetch_one(pool)
            .await?;
            if waiting >= count {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("fewer than {count} backends waited for a lock"))?
}

/// A request waits for the transaction of backend `$1`.
const BEHIND_THE_GATE: &str = "select exists (select 1 from pg_stat_activity a \
     where a.datname = current_database() and a.wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(a.pid)))";

/// One request waits for the transaction of backend `$1`, and another one waits for that request at the
/// profile's row.
const SECOND_AT_THE_PROFILE: &str = "select exists (select 1 from pg_stat_activity a \
     join pg_stat_activity b on a.pid = any(pg_blocking_pids(b.pid)) \
     where a.datname = current_database() and b.datname = current_database() \
     and a.wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(a.pid)) \
     and b.wait_event_type = 'Lock' and b.query like 'select id from profile where id = $1%')";

/// Wait until `check` holds for the backend `gate`. It names who waits for whom, so a short wait of
/// another backend does not count, as it does for [`lock_waits`].
async fn gate_wait(pool: &sqlx::PgPool, gate: i32, check: &'static str) -> anyhow::Result<()> {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(check).bind(gate).fetch_one(pool).await?;
            if waiting {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the expected lock wait did not come")?
}

/// Issue 626: a person corrects a record by hand while a person accepts an agent's change of the same record.
/// The correction takes the record-writer lock and then the record. An accept that takes the record first waits
/// for that lock while the correction waits for the record, until the server aborts one of the two.
#[tokio::test]
async fn an_agent_change_and_a_hand_correction_of_one_record_take_turns() -> R {
    let mut wrong = Vec::new();
    for of in &VERSIONED {
        let app = app().await?;
        let record = of.add(&app).await?;
        let proposal = of.propose(&app).await?;
        // The gate holds the record: the accept stops at it first, the correction comes second.
        let mut gate = app.rt.pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "select 1 from {} where id = $1 for update",
            of.table
        )))
        .bind(record)
        .execute(&mut *gate)
        .await?;
        let accept = format!("/review/{proposal}/accept");
        let correct = format!("{}/{record}/correct", of.path);
        let (accepted, corrected, released) = tokio::join!(
            app.post("alex", &accept, Some(json!({}))),
            async {
                lock_waits(&app.rt.pool, 1).await?;
                app.post("alex", &correct, Some(of.typed(json!({"reason": "synthetic"}))))
                    .await
            },
            async {
                let waited = lock_waits(&app.rt.pool, 2).await;
                gate.rollback().await?;
                waited
            }
        );
        released.with_context(|| of.kind)?;
        let (accepted, corrected) = (accepted?, corrected?);
        // the accept came first; the correction then finds a record that was replaced
        if (accepted.0, corrected.0) != (StatusCode::OK, StatusCode::CONFLICT) {
            wrong.push(format!("{}: accept {accepted:?}, correction {corrected:?}", of.kind));
            continue;
        }
        assert_eq!(of.status(&app, record).await?, "superseded", "{}", of.kind);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// The other pair of issue 626: an archive batch that cites the record. Both hold the profile, in modes that
/// exclude each other, before either takes the record-writer lock or the record, so the second waits for the first
/// with neither lock in hand.
#[tokio::test]
async fn an_agent_change_and_an_archive_batch_take_turns_on_the_profile() -> R {
    for of in &VERSIONED {
        for batch_first in [true, false] {
            let what = format!("{}, batch first {batch_first}", of.kind);
            let app = app().await?;
            let lab = saved_lab(&app, "92").await?;
            let record = of.add(&app).await?;
            let proposal = of.propose(&app).await?;
            // the date as the archive comparison reads it from the saved record
            let date: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select to_jsonb(r)->>'{}' from {} r where id = $1",
                of.date.0, of.table
            )))
            .bind(record)
            .fetch_one(&app.rt.pool)
            .await?;
            let (file, _) = original(&app).await?;
            let row = json!({
                "kind": of.kind, "source": {"sha256": file["sha256"], "page": 1},
                "fields": { of.label.0: of.label.1, of.date.0: date },
            });
            let path = sidecar_path(&app, &[lab_row(&file["sha256"], "92"), row]).await?;
            let (_, preview) = app.get("alex", &path).await?;
            for row in 0..2_usize {
                assert_eq!(preview["rows"][row]["outcome"], "exact", "{what}: {preview}");
            }
            // The gate stops the first of the two: the batch at the lab row, with the record-writer lock taken and
            // the record still to come; the accept at the record.
            let (gated, gated_id) = if batch_first {
                ("observation", lab)
            } else {
                (of.table, record)
            };
            let mut gate = app.rt.pool.begin().await?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "select 1 from {gated} where id = $1 for update"
            )))
            .bind(gated_id)
            .execute(&mut *gate)
            .await?;
            let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
                .fetch_one(&mut *gate)
                .await?;
            let accept = format!("/review/{proposal}/accept");
            let (accepted, batch, released) = tokio::join!(
                async {
                    if batch_first {
                        gate_wait(&app.rt.pool, gate_pid, BEHIND_THE_GATE).await?;
                    }
                    app.post("alex", &accept, Some(json!({}))).await
                },
                async {
                    if !batch_first {
                        gate_wait(&app.rt.pool, gate_pid, BEHIND_THE_GATE).await?;
                    }
                    app.post("alex", &path, Some(json!({"version": preview["version"]})))
                        .await
                },
                async {
                    let waited = gate_wait(&app.rt.pool, gate_pid, SECOND_AT_THE_PROFILE).await;
                    gate.rollback().await?;
                    waited
                }
            );
            released.with_context(|| format!("{what}: the second waits for the profile"))?;
            let (accepted, batch) = (accepted?, batch?);
            assert_eq!(accepted.0, StatusCode::OK, "{what}: {}", accepted.1);
            // a batch that comes second finds the record its preview showed replaced
            let expected = if batch_first {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            };
            assert_eq!(batch.0, expected, "{what}: {}", batch.1);
        }
    }
    Ok(())
}

/// A medicine, for the label photo tests of issue 641.
const MEDICINE: Versioned = Versioned {
    kind: "medication",
    table: "medication_statement",
    path: "/profiles/alex/records/medication",
    label: ("name", "Synthetic medicine"),
    date: ("started", "2026-09-14"),
    proposed: ("dose_text", "1 capsule"),
};

/// Add a label photo to a medicine of Alex, as the app sends it.
async fn add_label_photo(app: &App, medicine: Uuid) -> anyhow::Result<(StatusCode, Value)> {
    let boundary = "ownhealth-label-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"label.png\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(b"\x89PNG\r\n\x1a\nsynthetic label");
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::post(format!("{}/{medicine}/label", MEDICINE.path))
        .header(header::COOKIE, app.cookie("alex").await?)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))?;
    app.send(req).await
}

/// Hold the medicine's row until two backends wait for a lock, then let it go.
async fn hold_medicine_until_two_wait(app: &App, medicine: Uuid, held: tokio::sync::oneshot::Sender<()>) -> R {
    let mut gate = app.rt.pool.begin().await?;
    sqlx::query("select 1 from medication_statement where id = $1 for update")
        .bind(medicine)
        .execute(&mut *gate)
        .await?;
    let _ = held.send(());
    let waited = lock_waits(&app.rt.pool, 2).await;
    gate.rollback().await?;
    waited
}

/// Issue 641: a person adds a label photo to a medicine while a person accepts an agent's change of it. The
/// photo needs the profile and the medicine. If it takes the medicine first, it waits for the profile, which the
/// accept holds while the accept waits for the medicine, until the server aborts one of the two.
#[tokio::test]
async fn a_label_photo_and_an_agent_change_of_one_medicine_take_turns() -> R {
    let app = app().await?;
    let medicine = MEDICINE.add(&app).await?;
    let proposal = MEDICINE.propose(&app).await?;
    let accept = format!("/review/{proposal}/accept");
    let (held, gate) = tokio::sync::oneshot::channel();
    // The gate holds the medicine: the photo stops at it first, the accept comes second.
    let (released, photo, accepted) = tokio::join!(
        hold_medicine_until_two_wait(&app, medicine, held),
        async {
            gate.await?;
            add_label_photo(&app, medicine).await
        },
        async {
            lock_waits(&app.rt.pool, 1).await?;
            app.post("alex", &accept, Some(json!({}))).await
        }
    );
    released?;
    let (photo, accepted) = (photo?, accepted?);
    assert_eq!(
        (photo.0, accepted.0),
        (StatusCode::CREATED, StatusCode::OK),
        "photo {}, accept {}",
        photo.1,
        accepted.1
    );
    assert_eq!(MEDICINE.status(&app, medicine).await?, "superseded");
    assert_eq!(
        app.count(
            "select count(*) from medication_label l join medication_statement m on m.id = l.medication_id \
             where m.status = 'current'"
        )
        .await?,
        1,
        "the version the accept made keeps the photo"
    );
    Ok(())
}

/// The same with the deletion of the profile, which holds the profile while it waits for the medicine.
#[tokio::test]
async fn a_label_photo_and_the_deletion_of_its_profile_take_turns() -> R {
    let app = app().await?;
    let medicine = MEDICINE.add(&app).await?;
    let (held, gate) = tokio::sync::oneshot::channel();
    let (released, photo, deleted) = tokio::join!(
        hold_medicine_until_two_wait(&app, medicine, held),
        async {
            gate.await?;
            add_label_photo(&app, medicine).await
        },
        async {
            lock_waits(&app.rt.pool, 1).await?;
            let mut tx = app.rt.pool.begin().await?;
            ownhealth_auth::household::delete_profile(&mut tx, app.family.profile("alex")).await?;
            tx.commit().await?;
            anyhow::Ok(())
        }
    );
    released?;
    let photo = photo?;
    assert!(
        photo.0 == StatusCode::CREATED && deleted.is_ok(),
        "photo {photo:?}, deletion {deleted:?}"
    );
    assert_eq!(app.count("select count(*) from medication_statement").await?, 0);
    assert_eq!(app.count("select count(*) from medication_label").await?, 0);
    Ok(())
}

#[tokio::test]
async fn archive_mode_refuses_to_read_a_removed_fhir_file_again() -> R {
    use ownhealth_core::jobs::{JobContext, run_one};
    ownhealth_ingest_structured::register();
    let app = app().await?;
    let fhir: &[u8] = include_bytes!("../../../../fixtures/fhir/ips-alex.json");
    let files = [("synthetic.json", fhir)];
    let form = [("profile", "alex"), ("archive", "true")];
    let upload = || app.upload("alex", &form, &files);
    let (status, result) = upload().await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    let ctx = JobContext::new(app.rt.pool.clone(), app.rt.settings.clone(), app.rt.blobs.clone());
    run_one(&ctx, "core", Some(&["import.fhir_bundle".into()]))
        .await?
        .context("archive FHIR job")?;
    let doc: Uuid = sqlx::query_scalar("select id from document")
        .fetch_one(&app.rt.pool)
        .await?;
    let (status, response) = app
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason":"synthetic test"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    let (status, result) = upload().await?;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{result}");
    assert_eq!(
        result["detail"]["message"],
        ownhealth_core::documents::ARCHIVE_REMOVED_FHIR,
        "{result}"
    );
    assert_eq!(
        app.count("select count(*) from job where kind = 'import.fhir_bundle'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn a_pdf_row_held_for_its_unit_can_still_cite_an_exact_saved_reading() -> R {
    let app = app().await?;
    let (file, _) = original(&app).await?;
    let doc: Uuid = serde_json::from_value(file["document_id"].clone())?;
    // the row is held for its unit (text the normalizer cannot read on a test with no unit of its own),
    // on a page whose identity is confirmed: only the unit holds it
    sqlx::query(
        "update review_item set reasons = array_append(reasons, 'unit_dimension_mismatch'), row_conf = 0.99 \
         where document_id = $1",
    )
    .bind(doc)
    .execute(&app.rt.pool)
    .await?;
    sqlx::query("update document set identity_match = 'matched' where id = $1")
        .bind(doc)
        .execute(&app.rt.pool)
        .await?;
    let path = format!("/documents/{doc}/archive");
    // nothing saved to cite: it stays held, and is never saved as a new reading from here
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "skipped", "{preview}");
    let key = preview["rows"][0]["key"].clone();
    let (status, _) = app
        .post("alex", &path, Some(json!({"version":preview["version"], "key":key})))
        .await?;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(app.count("select count(*) from observation").await?, 0);

    // a saved reading it matches exactly: the row is compared, and the match needs its own approval
    let target = saved_lab(&app, "92").await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "identity", "{preview}");
    assert_eq!(preview["rows"][0]["matches"][0]["id"], json!(target), "{preview}");
    assert_eq!(
        app.post("alex", &path, Some(json!({"version":preview["version"]})))
            .await?,
        (StatusCode::OK, json!({"accepted":0}))
    );
    assert_eq!(
        app.post(
            "alex",
            &path,
            Some(json!({"version":preview["version"], "key":preview["rows"][0]["key"], "target":target}))
        )
        .await?,
        (StatusCode::OK, json!({"accepted":1}))
    );
    assert_eq!(app.count("select count(*) from observation_link").await?, 1);
    assert_eq!(app.count("select count(*) from observation").await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_sidecar_row_reads_the_unit_code_it_states_as_the_structured_import_does() -> R {
    let app = app().await?;
    // a structured result kept its received code ({INR}) beside display text nobody can read
    let saved = ObservationIn::from_json(json!({
        "profile_id": app.family.profile("alex"),
        "source_kind": "self_reported", "printed_name": "INR",
        "printed_value": "1.1", "value_num": "1.1", "printed_unit": "xyz", "unit_ucum": "{INR}",
        "loinc": "6301-6", "derivation_version": "test", "alias_group": "inr",
        "effective_at": "2026-09-15T00:00:00Z",
    }))?;
    store_lab(&app, &saved, EffectivePrecision::Date).await?;
    let (file, _) = original(&app).await?;
    let row = |code: Option<&str>| {
        let mut lab = json!({"alias_group":"inr", "date":"2026-09-15", "name":"INR", "value":"1.1", "unit":"xyz"});
        if let Some(code) = code {
            lab["unit_code"] = json!(code);
        }
        json!({"source": {"sha256": file["sha256"], "page": 1}, "kind": "observation", "lab": lab})
    };
    let preview = sidecar_preview(&app, &[row(Some("{INR}")), row(None), row(Some("-"))]).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    // the printed text alone, or a placeholder code, still reads as no unit
    assert_ne!(preview["rows"][1]["outcome"], "exact", "{preview}");
    assert_ne!(preview["rows"][2]["outcome"], "exact", "{preview}");
    Ok(())
}

/// The sources of the archive that an agent reads beside Alex's conditions.
async fn cited_beside_conditions(app: &App, token: &str) -> anyhow::Result<Vec<Value>> {
    let args = json!({"profile": "alex", "kind": "condition"});
    let listed = call_mcp(app, token, "list_records", args).await?;
    let records = listed["data"]["records"].as_array().context("records")?;
    anyhow::ensure!(records.len() == 2, "{listed}");
    Ok(records
        .iter()
        .filter_map(|record| record["corroborating_sources"].as_array())
        .flatten()
        .cloned()
        .collect())
}

/// Issue 654: a page moves to Lucía, and nothing reads its records again there. A move withdraws the records whose own
/// source names the file. No import of a page saves a clinical record, and the two ways that a person saves or cites
/// one beside a page do not name it in the record's own source:
/// - the source of an accepted proposal is the proposal, without a file;
/// - an archive row adds a link, with a source of its own, to a record that is saved already.
///
/// So both conditions stay with Alex. The link stays stored, and the reads that show a citation leave it out after the
/// move.
#[tokio::test]
async fn a_moved_page_leaves_an_accepted_and_a_cited_condition_on_the_old_profile() -> R {
    let app = app().await?;
    let token = app.pat().await?;
    let (file, _) = original(&app).await?;
    let doc = file["document_id"].as_str().context("document id")?;

    let proposal = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition", "op": "add",
        "fields": {"text": "Synthetic sprain"},
    });
    let queued = call_mcp(&app, &token, "propose_change", proposal).await?;
    let proposal = queued["data"]["proposal_id"].as_str().context("proposal id")?;
    let (status, answer) = app
        .post("alex", &format!("/review/{proposal}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let accepted: Uuid = serde_json::from_value(answer["result_ids"][0].clone())?;

    let fields = json!({"text": "Dermatitis", "onset": "2026-09-14"});
    let cited = saved_record(&app, "condition", fields.clone()).await?;
    let row = json!({"kind": "condition", "source": {"sha256": file["sha256"], "page": 1}, "fields": fields});
    let path = sidecar_path(&app, &[row]).await?;
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "exact", "{preview}");
    let approved = app
        .post("alex", &path, Some(json!({"version": preview["version"]})))
        .await?;
    assert_eq!(approved, (StatusCode::OK, json!({"accepted": 1})));

    let sources = cited_beside_conditions(&app, &token).await?;
    let [source] = sources.as_slice() else {
        anyhow::bail!("one citation before the move: {sources:?}");
    };
    let source_path = format!("/sources/{}", source.as_str().context("source id")?);
    let (status, shown) = app.get("alex", &source_path).await?;
    assert_eq!(status, StatusCode::OK, "{shown}");
    call_mcp(&app, &token, "get_source", json!({"src_id": source})).await?;

    let (status, moved) = app
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");
    for (condition, how) in [(accepted, "from an accepted proposal"), (cited, "cited by the archive")] {
        let (status, profile): (String, Uuid) =
            sqlx::query_as("select status, profile_id from condition where id = $1")
                .bind(condition)
                .fetch_one(&app.rt.pool)
                .await?;
        let alex = app.family.profile("alex");
        assert_eq!((status.as_str(), profile), ("current", alex), "the condition {how}");
    }

    // the link is stored; Alex's records, the source, the archive and the page itself no longer show it
    assert_eq!(app.count("select count(*) from archive_record_source").await?, 1);
    assert!(cited_beside_conditions(&app, &token).await?.is_empty());
    assert_eq!(app.get("alex", &source_path).await?.0, StatusCode::NOT_FOUND);
    let hidden = call_mcp(&app, &token, "get_source", json!({"src_id": source})).await;
    let hidden = hidden.err().context("an agent of Alex reads the source")?.to_string();
    assert!(hidden.contains("unknown"), "{hidden}");
    let (_, preview) = app.get("alex", &path).await?;
    assert_eq!(preview["rows"][0]["outcome"], "source_unavailable", "{preview}");
    let (status, facts) = app.get("alex", &format!("/documents/{doc}/facts")).await?;
    assert_eq!((status, facts), (StatusCode::OK, json!({"facts": []})));
    Ok(())
}
