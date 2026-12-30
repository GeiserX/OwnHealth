//! The Low and High marks a CGM summary leaves out, as `GET /profiles/{p}/cgm/summary` answers them:
//! beside the figures, to those who may read wearables, and with the export when it moves to another
//! profile. Synthetic values only.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use serde_json::{Value, json};
use uuid::Uuid;

const EXPORT: &[u8] = b"Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,\
    Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
    Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n\
    1,2026-03-01T08:00:00,EGV,,,,iOS G7,110,,,,,9000000,8M4TQZ\n\
    2,2026-03-01T08:05:00,EGV,,,,iOS G7,Low,,,,,9000300,8M4TQZ\n\
    3,2026-03-01T08:10:00,EGV,,,,iOS G7,Low,,,,,9000600,8M4TQZ\n\
    4,2026-03-01T08:15:00,EGV,,,,iOS G7,High,,,,,9000900,8M4TQZ\n";

const URI: &str = "cgm/summary?end=2026-03-10";

/// Store the export on a profile and import it, as the upload job does.
async fn export_on(a: &App, slug: &str) -> anyhow::Result<Uuid> {
    let profile = a.family.profile(slug);
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), EXPORT)?;
    let payload = json!({
        "profile_id": profile.to_string(),
        "household_id": a.family.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "clarity.csv",
    });
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_structured::retract::lock_exports(&mut tx, profile, "cgm_csv").await?;
    let doc = ownhealth_ingest_structured::jobs::document_of_type(
        &mut tx,
        &a.rt.blobs,
        &payload,
        "text/csv",
        "upload",
        ownhealth_core::documents::WEARABLES_DOC_TYPE,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    ownhealth_devices::cgm_csv::import_cgm_csv(&mut tx, &a.rt.blobs, doc, None, None).await?;
    tx.commit().await?;
    Ok(doc)
}

async fn outside_range(a: &App, slug: &str) -> anyhow::Result<Value> {
    let (s, v) = a.get("alex", &format!("/profiles/{slug}/{URI}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(v["outside_range"].clone())
}

#[tokio::test]
async fn the_summary_answers_the_readings_it_counts_and_the_marks_it_leaves_out() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    export_on(&a, "alex").await?;
    let (s, v) = a.get("alex", &format!("/profiles/alex/{URI}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["readings"], json!(1), "{v}");
    assert_eq!(
        v["outside_range"],
        json!({"below": 2, "above": 1, "exports_not_counted": 0}),
        "{v}"
    );
    // a member who may not read wearables gets no count
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(vec!["read:summary", "read:records"])
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a.get("sam", &format!("/profiles/alex/{URI}")).await?;
    assert!(matches!(s, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND), "{s} {v}");
    assert!(v.get("outside_range").is_none(), "{v}");
    Ok(())
}

#[tokio::test]
async fn an_export_moved_to_another_profile_takes_its_marks_with_it() -> R {
    let a = app().await?;
    ownhealth_devices::register();
    let doc = export_on(&a, "alex").await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        outside_range(&a, "alex").await?,
        json!({"below": 0, "above": 0, "exports_not_counted": 0})
    );
    // until its import for Lucía has run, her summary does not know what the file holds
    assert_eq!(
        outside_range(&a, "lucia").await?,
        json!({"below": null, "above": null, "exports_not_counted": 1})
    );
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, None).await?;
    assert_eq!(
        outside_range(&a, "lucia").await?,
        json!({"below": 2, "above": 1, "exports_not_counted": 0})
    );
    let owners: Vec<Uuid> = sqlx::query_scalar("select distinct profile_id from cgm_marker")
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(owners, [a.family.profile("lucia")]);
    Ok(())
}
