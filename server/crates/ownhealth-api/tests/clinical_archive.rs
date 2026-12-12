mod lane_i;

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
    assert_eq!(preview["rows"][1]["matches"][0]["value"], "92");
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
    for (time_known, precision) in [(false, "date"), (true, "exact")] {
        let app = app().await?;
        let (file, _) = original(&app).await?;
        let doc = serde_json::from_value(file["document_id"].clone())?;
        let (id, _) = candidate(&app, doc).await?;
        sqlx::query("update review_item set payload = payload || jsonb_build_object('archive_time_known', $2::boolean) where id = $1")
            .bind(id).bind(time_known).execute(&app.rt.pool).await?;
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
        assert_eq!(
            app.get("alex", &format!("/documents/{id}/archive")).await?.0,
            StatusCode::NOT_FOUND
        );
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
    let access = TransferAccess::for_document_token(&mut tx, token, app.family.profile("alex")).await?;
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
    let mut tx = app.rt.pool.begin().await?;
    import_transfer::approve(&mut tx, &app.rt.blobs, &reviewer, queued.proposal_id, None).await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn date_only_manual_match_check_holds_the_archive_lock() -> R {
    let app = app().await?;
    let mut manual = app.rt.pool.begin().await?;
    let observation = lab_observation(&app, "92")?;
    assert!(
        ownhealth_core::dedup::same_manual_observations(&mut manual, &observation, "date")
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
