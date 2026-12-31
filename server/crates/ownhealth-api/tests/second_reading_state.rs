//! What the Documents page is told about a device export whose readings a later import has to bring back (#686): its
//! own state, in the list and in the detail, whatever became of the job. Synthetic files only.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::access::set_grant;
use ownhealth_core::documents::{
    DROP_MOVED_JOB, NewDocument, REIMPORTED_EXPORTS, WEARABLES_DOC_TYPE, create_document, job_kind, stored_mime,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// A stored document of Alex's with these flags.
async fn stored(a: &App, name: &str, mime: &str, flags: Value) -> anyhow::Result<Uuid> {
    let alex = a.family.profile("alex");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), name.as_bytes())?;
    let mut c = a.conn().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some(name),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(a.family.household_id, Some(alex), &sha, mime, name.len() as i64)
        },
    )
    .await?
    .id;
    set_flags(a, doc, flags).await?;
    Ok(doc)
}

async fn set_flags(a: &App, doc: Uuid, flags: Value) -> R {
    sqlx::query("update document set flags = $2 where id = $1")
        .bind(doc)
        .bind(flags)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// An export of `kind` as the retraction of another one leaves it: its own flag, and no import mark.
async fn owing(a: &App, kind: &str, flag: &str) -> anyhow::Result<Uuid> {
    let mime = stored_mime(kind).unwrap_or_default();
    stored(a, kind, mime, json!({ flag: {} })).await
}

/// A job of `kind` that names `doc`, in `state`.
async fn job(a: &App, kind: &str, doc: Uuid, state: &str) -> R {
    sqlx::query("insert into job (kind, payload, state) values ($1, jsonb_build_object('document_id', $2::text), $3)")
        .bind(kind)
        .bind(doc.to_string())
        .bind(state)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// The entry of `doc` in Alex's documents, as `who` lists them.
async fn listed(a: &App, who: &str, doc: Uuid) -> anyhow::Result<Value> {
    let (s, v) = a.get(who, "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let items = v["items"].as_array().cloned().unwrap_or_default();
    let item = items.into_iter().find(|i| i["id"] == json!(doc.to_string()));
    item.ok_or_else(|| anyhow::anyhow!("{doc} is not listed: {v}"))
}

/// The document says what it owes, not the job: with no job left, or only an ended one, the reading failed.
#[tokio::test]
async fn each_kind_of_export_says_in_the_list_and_the_detail_that_its_reading_is_owed() -> R {
    let a = app().await?;
    for (kind, flag) in REIMPORTED_EXPORTS {
        let import = job_kind(kind).unwrap_or_default();
        let doc = owing(&a, kind, flag).await?;
        for (state, expected) in [
            (None, "failed"),
            (Some("queued"), "queued"),
            (Some("running"), "queued"),
            (Some("failed"), "failed"),
            (Some("dead"), "failed"),
        ] {
            sqlx::query("delete from job").execute(&a.rt.pool).await?;
            if let Some(state) = state {
                job(&a, import, doc, state).await?;
            }
            let case = format!("{kind}, job {state:?}");
            assert_eq!(listed(&a, "alex", doc).await?["reading"], expected, "{case}");
            let (s, detail) = a.get("alex", &format!("/documents/{doc}")).await?;
            assert_eq!(s, StatusCode::OK, "{case}: {detail}");
            assert_eq!(detail["reading"], expected, "{case}, the detail");
        }
        // the reading that saves its mark ends it, although the dead job of before is still there
        set_flags(&a, doc, json!({ flag: {}, "import": {"accepted": 1} })).await?;
        assert_eq!(listed(&a, "alex", doc).await?.get("reading"), None, "{kind}, imported");
        let (_, detail) = a.get("alex", &format!("/documents/{doc}")).await?;
        assert_eq!(detail.get("reading"), None, "{kind}, imported, the detail");
    }
    Ok(())
}

/// A move also queues the removal of the old copy, which names the document. It reads nothing, so it is no reason to
/// wait. The import of another document is none either.
#[tokio::test]
async fn only_the_import_of_the_export_itself_counts_as_waiting() -> R {
    let a = app().await?;
    let doc = owing(&a, "libreview_csv", "cgm_csv").await?;
    let other = owing(&a, "garmin_zip", "garmin").await?;
    job(&a, DROP_MOVED_JOB, doc, "queued").await?;
    assert_eq!(listed(&a, "alex", doc).await?["reading"], "failed");
    job(&a, "import.garmin_zip", other, "queued").await?;
    assert_eq!(listed(&a, "alex", other).await?["reading"], "queued");
    assert_eq!(listed(&a, "alex", doc).await?["reading"], "failed");
    Ok(())
}

/// A withdrawn export brings nothing back. A file without the flag of an export was never one: a table, or a
/// Gadgetbridge database of several people, whose import leaves its mark and no flag.
#[tokio::test]
async fn a_withdrawn_export_and_a_file_that_is_no_export_owe_nothing() -> R {
    let a = app().await?;
    let withdrawn = owing(&a, "libreview_csv", "cgm_csv").await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(withdrawn)
        .execute(&a.rt.pool)
        .await?;
    let table = stored(&a, "table.csv", "text/csv", json!({})).await?;
    let shared = stored(
        &a,
        "shared",
        "application/vnd.sqlite3",
        json!({"import": {"accepted": 0}}),
    )
    .await?;
    for (what, doc) in [("withdrawn", withdrawn), ("a table", table), ("several people", shared)] {
        assert_eq!(listed(&a, "alex", doc).await?.get("reading"), None, "{what}");
    }
    Ok(())
}

/// Who may see the export sees that its reading failed: it needs neither the review right nor read:sensitive, which
/// the import mark needs. An imported export looks the same to that reader, without the state.
#[tokio::test]
async fn a_viewer_without_sensitive_data_sees_that_a_reading_failed() -> R {
    let a = app().await?;
    let owes = owing(&a, "garmin_zip", "garmin").await?;
    let mime = stored_mime("strava_zip").unwrap_or_default();
    let imported = stored(&a, "imported", mime, json!({"strava": {}, "import": {"accepted": 1}})).await?;
    let scopes = ["read:summary", "read:wearables"]
        .map(String::from)
        .into_iter()
        .collect();
    let (sam, alex) = (a.family.user("sam"), a.family.profile("alex"));
    let mut c = a.conn().await?;
    set_grant(
        &mut c,
        sam,
        alex,
        "viewer",
        Some(&scopes),
        Some(a.family.user("alex")),
        None,
    )
    .await?;
    drop(c);
    assert_eq!(listed(&a, "sam", owes).await?["reading"], "failed");
    let item = listed(&a, "sam", imported).await?;
    assert_eq!(item["flags"], json!({"strava": {}}), "the mark needs read:sensitive");
    assert_eq!(item.get("reading"), None);
    Ok(())
}

/// Two CGM exports overlap, and the first is withdrawn. The reading that brings the shared value back to the second
/// one dies. The list says so until the same file is uploaded again.
#[tokio::test]
async fn a_cgm_export_says_that_its_second_reading_failed_until_it_is_uploaded_again() -> R {
    const FIRST: &str = "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,\
Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n\
1,2026-11-14T20:00:17,EGV,,,,iOS G7,120,,,,,3456000,7Q2RLX\n";
    let second = format!("{FIRST}2,2026-11-14T20:05:17,EGV,,,,iOS G7,121,,,,,3456300,7Q2RLX\n");
    let a = app().await?;
    ownhealth_devices::register();
    let ctx = a.rt.job_context();
    let fields = [("profile", "alex"), ("timezone", "Europe/Madrid")];
    let mut docs = Vec::new();
    for (name, text) in [("first.csv", FIRST), ("second.csv", second.as_str())] {
        let (s, v) = a.upload("alex", &fields, &[(name, text.as_bytes())]).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        ownhealth_core::jobs::drain(&ctx, "core", 50, None).await?;
        let doc: Uuid = sqlx::query_scalar("select id from document where filename = $1")
            .bind(name)
            .fetch_one(&a.rt.pool)
            .await?;
        docs.push(doc);
    }
    let (first, kept) = (docs[0], docs[1]);
    let readings = format!("select count(*) from wearable_sample where document_id = '{kept}'");
    assert_eq!(a.count(&readings).await?, 1, "the first export holds the shared value");

    let withdraw = format!("/documents/{first}/retract");
    let (s, v) = a.post("alex", &withdraw, Some(json!({"reason": "wrong file"}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(listed(&a, "alex", kept).await?["reading"], "queued");
    let died = sqlx::query(
        "update job set state = 'dead', finished_at = now(), last_error = 'gave up' \
         where kind = 'import.cgm_csv' and state = 'queued'",
    )
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(died.rows_affected(), 1);
    assert_eq!(listed(&a, "alex", kept).await?["reading"], "failed");
    assert_eq!(a.count(&readings).await?, 1, "the shared value is missing");

    let (s, v) = a.upload("alex", &fields, &[("second.csv", second.as_bytes())]).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    ownhealth_core::jobs::drain(&ctx, "core", 50, None).await?;
    assert_eq!(listed(&a, "alex", kept).await?.get("reading"), None);
    assert_eq!(a.count(&readings).await?, 2);
    Ok(())
}

/// The document in Alex's list and in its detail, and Alex's job list. The count of open review items is left out: a failed
/// import has one.
async fn told(a: &App, doc: Uuid) -> anyhow::Result<([Value; 2], Value)> {
    let (s, detail) = a.get("alex", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::OK, "{detail}");
    let mut files = [listed(a, "alex", doc).await?, detail];
    for file in &mut files {
        if let Some(file) = file.as_object_mut() {
            file.shift_remove("open_review");
        }
    }
    let (s, jobs) = a.get("alex", "/jobs").await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    Ok((files, jobs))
}

/// The second reading of an Apple Health export, for a reader who may not open every profile. The file says `queued` or
/// `failed` and changes in nothing else but its missing summary. The job list never holds the job. So neither tells why
/// the file is read again, which file left, a count, or why the reading failed. Who may review and may open the file
/// reads the importer's error in the "Import failed" item. The word goes when the reading ends, and after a failure when
/// the same file is uploaded again, as the page says.
#[tokio::test]
async fn a_second_reading_is_told_as_a_state_alone() -> R {
    use ownhealth_core::jobs::{self, JobError};
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    const JOB: &str = "import.apple_health";
    let export = |days: i64| -> anyhow::Result<Vec<u8>> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let spec = ExportSpec {
            days,
            ..ExportSpec::default()
        };
        write_export_to(&mut buf, &spec)?;
        Ok(buf.into_inner())
    };
    let (earlier, later) = (export(3)?, export(5)?);
    let kinds = [JOB.to_string()];
    ownhealth_ingest_structured::register();
    for fails in [false, true] {
        let a = app().await?;
        let ctx = a.rt.job_context();
        let mut docs = Vec::new();
        for (name, bytes) in [("earlier.zip", &earlier), ("later.zip", &later)] {
            let (s, v) = a
                .upload("alex", &[("profile", "alex")], &[(name, bytes.as_slice())])
                .await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
            let doc: Uuid = sqlx::query_scalar("select id from document where filename = $1")
                .bind(name)
                .fetch_one(&a.rt.pool)
                .await?;
            docs.push(doc);
        }
        let (left, kept) = (docs[0], docs[1]);
        let (imported, _) = told(&a, kept).await?;
        for file in &imported {
            let mark = &file["flags"]["import"];
            assert!(mark["total"].is_i64() && mark.get("skipped").is_none(), "{file}");
        }
        let owes = |state: &str| {
            imported.clone().map(|mut file| {
                file["reading"] = json!(state);
                if let Some(flags) = file["flags"].as_object_mut() {
                    flags.shift_remove("import");
                }
                file
            })
        };

        let reason = Some(json!({"reason": "wrong file"}));
        let (s, v) = a.post("alex", &format!("/documents/{left}/retract"), reason).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (again, payload): (i64, Value) = sqlx::query_as("select id, payload from job where dedupe_key = $1")
            .bind(format!("{JOB}:reimport:{kept}"))
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(
            payload,
            json!({"document_id": kept}),
            "the job itself names no other file"
        );
        let asked = format!("/jobs?ids={again}");
        let (files, listed_jobs) = told(&a, kept).await?;
        assert_eq!(files, owes("queued"), "while it waits");
        assert_eq!(a.get("alex", &asked).await?.1["jobs"], json!([]), "while it waits");

        if fails {
            let job = jobs::claim(&a.rt.pool, "core", &ctx.worker_id, Some(&kinds)).await?;
            let job = job.ok_or_else(|| anyhow::anyhow!("no reading waits"))?;
            assert_eq!(job.id, again);
            let lost = JobError::permanent("made-up failure: earlier.zip left with 108 readings");
            assert_eq!(jobs::fail(&a.rt.pool, &job, &lost, &ctx.worker_id).await?, "dead");
            let (files, jobs_then) = told(&a, kept).await?;
            assert_eq!(files, owes("failed"), "after it failed");
            assert_eq!(a.get("alex", &asked).await?.1["jobs"], json!([]), "after it failed");
            assert_eq!(jobs_then, listed_jobs, "after it failed");
            let (s, v) = a
                .upload("alex", &[("profile", "alex")], &[("later.zip", later.as_slice())])
                .await?;
            assert_eq!(s, StatusCode::OK, "{v}");
        }
        jobs::drain(&ctx, "core", 5, Some(&kinds)).await?;
        let (files, jobs_then) = told(&a, kept).await?;
        assert_eq!(files, imported, "after it ended, failed before: {fails}");
        assert_eq!(a.get("alex", &asked).await?.1["jobs"], json!([]), "after it ended");
        if !fails {
            assert_eq!(jobs_then, listed_jobs, "after it ended");
        }
    }
    Ok(())
}
