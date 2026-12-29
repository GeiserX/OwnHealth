//! Builders shared by the core tests (`tests/factories.py`). Synthetic values only.
#![allow(dead_code)]

use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::demo_pdf::{BBox, LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::jobs::{self, JobContext};
use ownhealth_core::observations::ObservationIn;
use ownhealth_core::provenance::SrcIn;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub type R = anyhow::Result<()>;

/// Runs the queued PDF import `job` on a full disk after its 30 days of waiting: it ends dead with its
/// review item, as in a real queue.
pub async fn end_the_wait_for_space(pool: &PgPool, ctx: &JobContext, job: i64) -> R {
    let state = give_up_on_space(pool, ctx, job).await?;
    anyhow::ensure!(state == "dead", "{state}");
    Ok(())
}

/// The same for an import whose review item may be refused. Returns the state it ended in.
pub async fn give_up_on_space(pool: &PgPool, ctx: &JobContext, job: i64) -> anyhow::Result<String> {
    jobs::register_handler("import.pdf", |_ctx, _job| {
        Box::pin(async {
            let full = ownhealth_core::storage::Full::unmeasured(ownhealth_core::storage::Volume::Documents);
            Err(ownhealth_core::Error::from(full).into())
        })
    });
    sqlx::query("update job set created_at = now() - make_interval(days => $2) where id = $1")
        .bind(job)
        .bind(jobs::STORAGE_WAIT_DAYS + 1)
        .execute(pool)
        .await?;
    let ran = jobs::run_one(ctx, "core", Some(&["import.pdf".to_string()])).await?;
    anyhow::ensure!(ran.is_some_and(|j| j.id == job), "another job ran");
    let (state, error): (String, String) = sqlx::query_as("select state, last_error from job where id = $1")
        .bind(job)
        .fetch_one(pool)
        .await?;
    anyhow::ensure!(error.starts_with(jobs::STORAGE_WAIT_OVER), "{state}: {error}");
    Ok(state)
}

/// Refuses every `job_failed` review item, as a full disk does, until [`take_failure_items`].
pub async fn refuse_failure_items(pool: &PgPool) -> R {
    sqlx::raw_sql(
        "create function refuse_item() returns trigger language plpgsql as $$ begin \
         if new.kind = 'job_failed' then raise exception 'synthetic'; end if; return new; end $$; \
         create trigger refuse_item before insert on review_item for each row execute function refuse_item();",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn take_failure_items(pool: &PgPool) -> R {
    sqlx::query("drop trigger refuse_item on review_item")
        .execute(pool)
        .await?;
    Ok(())
}

/// The import `job` waits for space for another hour, and its document is withdrawn meanwhile.
pub async fn wait_and_withdraw(conn: &mut PgConnection, job: i64) -> R {
    sqlx::query(
        "update job set run_after = now() + interval '1 hour', \
           last_error = 'StorageFullError: not enough free space for document storage. ' where id = $1",
    )
    .bind(job)
    .execute(&mut *conn)
    .await?;
    let withdrawn = sqlx::query(
        "update document set status = 'retracted', status_reason = 'synthetic' \
         where id = (select (payload->>'document_id')::uuid from job where id = $1)",
    )
    .bind(job)
    .execute(conn)
    .await?;
    anyhow::ensure!(withdrawn.rows_affected() == 1, "no document");
    Ok(())
}

pub async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

pub fn obs(profile_id: Uuid, value: &str) -> ObservationIn {
    obs_with(profile_id, value, "ldl_c", "13457-7", "2026-09-14")
}

pub fn obs_with(profile_id: Uuid, value: &str, group: &str, loinc: &str, day: &str) -> ObservationIn {
    let v = json!({
        "profile_id": profile_id,
        "printed_name": "Colesterol LDL",
        "printed_value": value,
        "printed_unit": "mg/dL",
        "printed_ref_range": "< 130",
        "value_num": value,
        "ref_high": "130",
        "loinc": loinc,
        "alias_group": group,
        "unit_ucum": "mg/dL",
        "value_canonical": value,
        "unit_canonical": "mg/dL",
        "derivation_version": "test",
        "effective_at": format!("{day}T08:00:00+00:00"),
    });
    ObservationIn::from_json(v).unwrap_or_else(|e| panic!("bad test observation: {e}"))
}

pub fn manual_src() -> SrcIn {
    SrcIn::manual(None)
}

/// A one-page synthetic LabNorte PDF stored as a document. Returns (document_id, bboxes).
pub async fn lab_document(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    fam: &Family,
    slug: &str,
) -> anyhow::Result<(Uuid, Vec<BBox>)> {
    let (pdf, boxes) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-T",
        pages: vec![vec![
            LabRow::new("Colesterol LDL", "97", "mg/dL", "< 130"),
            LabRow::new("Vitamina D", "24", "ng/mL", "30 - 100").flagged("L"),
        ]],
    });
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let r = create_document(
        conn,
        &NewDocument {
            filename: Some("labnorte.pdf"),
            pages: Some(1),
            ..NewDocument::upload(
                fam.household_id,
                Some(fam.profile(slug)),
                &sha,
                "application/pdf",
                pdf.len() as i64,
            )
        },
    )
    .await?;
    Ok((r.id, boxes.into_iter().next().unwrap_or_default()))
}
