//! Rederive reads a row's timing as it was entered: it judges age-specific ranges on the local
//! date the result was printed with, and the copy it writes keeps the precision, local date and
//! UTC offset of the row it replaces. Synthetic family only.

use chrono::{DateTime, FixedOffset, NaiveDate};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::observations::{
    CommitOptions, Committed, EffectivePrecision, Observation, ObservationIn, commit_observation, get_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::TestDb;
use ownhealth_normalize::{RowIn, normalize_row, rederive};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

async fn commit(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    effective_precision: EffectivePrecision,
) -> anyhow::Result<Committed> {
    let opts = CommitOptions {
        effective_precision,
        ..CommitOptions::new("person")
    };
    Ok(commit_observation(conn, obs, &SrcRef::New(SrcIn::manual(None)), opts).await?)
}

async fn replacement(conn: &mut PgConnection, old: Uuid) -> anyhow::Result<Observation> {
    let id: Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(old)
        .fetch_one(&mut *conn)
        .await?;
    get_observation(conn, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("replacement row"))
}

/// Sam turns 18 on the local date of the measurement, though its UTC date is the day before. The
/// row was judged by the adult range; rederive must judge it the same way and change nothing.
#[tokio::test]
async fn rederive_judges_an_age_range_on_the_local_date() -> R {
    judges_on_the_local_date(EffectivePrecision::Exact, "person").await
}

/// The same for an imported row, which stores no local date: its FHIR resource keeps the offset.
#[tokio::test]
async fn rederive_judges_an_imported_row_on_its_source_date() -> R {
    judges_on_the_local_date(EffectivePrecision::Unspecified, "import").await
}

async fn judges_on_the_local_date(precision: EffectivePrecision, accepted_by: &str) -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    // the session date of the instant is the day before the local date
    sqlx::query("set local timezone = 'UTC'").execute(&mut *tx).await?;
    let f = family(&mut tx).await?;
    let sam = f.profile("sam");
    sqlx::query("update profile set birth_date = date '2008-03-01' where id = $1")
        .bind(sam)
        .execute(&mut *tx)
        .await?;
    let at = DateTime::<FixedOffset>::parse_from_rfc3339("2026-03-01T00:30:00+02:00")?;
    let n = normalize_row(
        &mut tx,
        &RowIn {
            profile_id: sam,
            printed_name: "Synthetic titre",
            printed_value: "1/60",
            printed_unit: None,
            printed_range: Some("Children: <1/40; Adults: <1/80"),
            printed_flag: None,
            effective_at: at,
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    assert_eq!(n.observation.interpretation.as_deref(), Some("N"));
    assert_eq!(n.observation.ref_applies, Some(json!({"age_min": 18})));
    let opts = CommitOptions {
        effective_precision: precision,
        ..CommitOptions::new(accepted_by)
    };
    let row = commit_observation(&mut tx, &n.observation, &SrcRef::New(SrcIn::manual(None)), opts).await?;

    assert_eq!(rederive(&mut tx, Some(sam), None).await?, 0);
    let kept = get_observation(&mut tx, row.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("titre"))?;
    assert_eq!(kept.status, "current");
    assert_eq!(kept.interpretation.as_deref(), Some("N"));
    Ok(())
}

/// A row whose derived layer changes is replaced by a copy with the same timing: an exact row keeps
/// its offset and local date, a date-only row keeps its date.
#[tokio::test]
async fn rederive_keeps_the_entered_timing() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    // written by an older normalizer: no canonical value, so rederive replaces it
    let stale = |effective_at: &str| {
        ObservationIn::from_json(json!({
            "profile_id": alex,
            "printed_name": "Colesterol LDL",
            "printed_value": "3,4",
            "printed_unit": "mmol/L",
            "value_num": "3.4",
            "alias_group": "ldl_c",
            "derivation_version": "test",
            "effective_at": effective_at,
        }))
    };
    let exact = commit(&mut tx, &stale("2026-09-14T00:30:00+02:00")?, EffectivePrecision::Exact).await?;
    let dated = commit(&mut tx, &stale("2026-09-20T12:00:00+00:00")?, EffectivePrecision::Date).await?;
    let unspecified = commit(
        &mut tx,
        &stale("2026-09-15T00:30:00+02:00")?,
        EffectivePrecision::Unspecified,
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 3);

    let new = replacement(&mut tx, exact.id).await?;
    assert!(new.value_canonical.is_some());
    assert_eq!(new.precision(), EffectivePrecision::Exact);
    assert_eq!(new.effective_offset_minutes, Some(120));
    assert_eq!(new.effective_date, NaiveDate::from_ymd_opt(2026, 9, 14));
    assert_eq!(
        new.effective_at_with_offset(),
        Some(DateTime::parse_from_rfc3339("2026-09-14T00:30:00+02:00")?)
    );

    let new = replacement(&mut tx, dated.id).await?;
    assert_eq!(new.precision(), EffectivePrecision::Date);
    assert_eq!(new.effective_offset_minutes, None);
    assert_eq!(new.effective_date, NaiveDate::from_ymd_opt(2026, 9, 20));

    // no offset column: the resource keeps the entered offset, so the next rederive reads it too
    let new = replacement(&mut tx, unspecified.id).await?;
    assert_eq!(new.precision(), EffectivePrecision::Unspecified);
    let written = new.fhir["effectiveDateTime"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("effectiveDateTime"))?;
    assert_eq!(
        DateTime::parse_from_rfc3339(written)?.offset().local_minus_utc(),
        2 * 3600
    );
    Ok(())
}
