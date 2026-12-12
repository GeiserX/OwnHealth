//! Clinical history as of the sheet date, including records from older imports.
mod common;

use chrono::NaiveDate;
use common::{Seeded, as_of, seeded};
use ownhealth_core::access::{ProfileIn, all_scopes, create_profile};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, active_medications, add_record, list_records};
use ownhealth_rules::{prevention, summary};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn profile(s: &Seeded, conn: &mut PgConnection) -> anyhow::Result<Uuid> {
    let household_id = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(s.pid("alex"))
        .fetch_one(&mut *conn)
        .await?;
    Ok(create_profile(
        conn,
        &ProfileIn {
            household_id,
            slug: "jordan".into(),
            display_name: "Jordan Test".into(),
            relationship: Some("other".into()),
            birth_date: NaiveDate::from_ymd_opt(1974, 3, 10),
            sex_at_birth: Some("female".into()),
            country: Some("US".into()),
            ..ProfileIn::default()
        },
    )
    .await?)
}

async fn add(conn: &mut PgConnection, pid: Uuid, kind: &str, mut body: Value) -> R {
    body["profile_id"] = json!(pid);
    add_record(
        conn,
        &RecordIn::from_json(kind, body)?,
        &SrcRef::New(SrcIn::manual(None)),
        RecordOptions::new("person"),
    )
    .await?;
    Ok(())
}

async fn sheet(conn: &mut PgConnection, pid: Uuid, as_of: NaiveDate) -> anyhow::Result<Value> {
    let opts = summary::Options {
        lang: "en".into(),
        specialty: "ips".into(),
        sensitive_open: false,
        as_of,
    };
    Ok(summary::build(conn, pid, &all_scopes(), &opts).await?)
}

#[tokio::test]
async fn a_manual_allergy_needs_explicit_confirmation() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    add(&mut tx, pid, "allergy", json!({"substance": "Latex"})).await?;
    let rows = list_records(&mut tx, "allergy", pid, None, false).await?;
    assert_eq!(rows[0]["verification_status"], "unconfirmed");
    assert_eq!(
        rows[0]["fhir"]["verificationStatus"]["coding"][0]["code"],
        "unconfirmed"
    );
    Ok(())
}

#[tokio::test]
async fn an_old_default_is_not_source_confirmation() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    for (substance, resource) in [
        ("Latex", json!({"resourceType": "AllergyIntolerance"})),
        (
            "Peanut",
            json!({"resourceType": "AllergyIntolerance", "verificationStatus": {"text": "Unknown"}}),
        ),
        (
            "Pollen",
            json!({"resourceType": "AllergyIntolerance", "verificationStatus": {"coding": [{"code": "confirmed"}]}}),
        ),
    ] {
        add(
            &mut tx,
            pid,
            "allergy",
            json!({"substance": substance, "verification_status": "confirmed", "fhir": resource}),
        )
        .await?;
    }
    let doc = sheet(&mut tx, pid, as_of()).await?;
    let allergies = doc["allergies"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("allergies"))?;
    assert_eq!(allergies.len(), 3);
    for row in allergies {
        assert_eq!(
            row["verification"] == "confirmed",
            row["substance"] == "Pollen",
            "{row}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_end_date_overrides_the_default_active_status() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    add(
        &mut tx,
        pid,
        "condition",
        json!({"text": "Ended episode", "onset": "2025-02-01", "abatement": "2026-01-15"}),
    )
    .await?;
    add(
        &mut tx,
        pid,
        "condition",
        json!({"text": "Future episode", "onset": "2027-01-01"}),
    )
    .await?;
    let doc = sheet(&mut tx, pid, as_of()).await?;
    assert_eq!(doc["conditions"], json!([]));
    assert_eq!(doc["past_conditions"][0]["name"], "Ended episode");
    assert_eq!(doc["past_conditions"][0]["status"], "resolved on 2026-01-15");
    assert!(doc["past_conditions"][1].is_null());
    Ok(())
}

#[tokio::test]
async fn a_resolved_episode_was_active_until_its_end_date() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    add(
        &mut tx,
        pid,
        "condition",
        json!({"text": "Episode", "clinical_status": "resolved",
        "onset": "2024-01-01", "abatement": "2025-06-01"}),
    )
    .await?;
    let during = sheet(&mut tx, pid, "2025-03-01".parse()?).await?;
    assert_eq!(during["conditions"][0]["name"], "Episode");
    assert_eq!(during["past_conditions"], json!([]));
    for date in ["2025-06-01", "2025-07-01"] {
        let after = sheet(&mut tx, pid, date.parse()?).await?;
        assert_eq!(after["conditions"], json!([]));
        assert_eq!(after["past_conditions"][0]["name"], "Episode");
    }
    Ok(())
}

#[tokio::test]
async fn a_future_effective_date_also_delays_a_condition_without_onset() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    add(
        &mut tx,
        pid,
        "condition",
        json!({"text": "Later", "effective_at": "2027-01-01T00:00:00Z"}),
    )
    .await?;
    let doc = sheet(&mut tx, pid, as_of()).await?;
    assert_eq!(doc["conditions"], json!([]));
    assert_eq!(doc["past_conditions"], json!([]));
    Ok(())
}

#[tokio::test]
async fn intended_and_planned_medicines_are_not_in_use() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    add(
        &mut tx,
        pid,
        "medication",
        json!({"name": "Intended", "fhir": {
            "resourceType": "MedicationStatement", "status": "intended"
        }}),
    )
    .await?;
    for intent in ["plan", "proposal", "directive", "option"] {
        add(
            &mut tx,
            pid,
            "medication",
            json!({"name": intent, "fhir": {
                "resourceType": "MedicationRequest", "status": "active", "intent": intent
            }}),
        )
        .await?;
    }
    add(&mut tx, pid, "medication", json!({"name": "Current"})).await?;
    let active = active_medications(&mut tx, pid, Some(as_of()), None, None, false).await?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["name"], "Current");
    let doc = sheet(&mut tx, pid, as_of()).await?;
    assert_eq!(doc["medications"][0]["name"], "Current");
    assert!(doc["medications"][1].is_null());
    Ok(())
}

#[tokio::test]
async fn an_unfinished_procedure_does_not_close_screening() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = profile(&s, &mut tx).await?;
    for (status, expected) in [("in-progress", "due"), ("completed", "up_to_date")] {
        add(
            &mut tx,
            pid,
            "procedure",
            json!({"text": "Colonoscopy", "performed": "2025-03-01",
            "fhir": {"resourceType": "Procedure", "status": status}}),
        )
        .await?;
        let doc = prevention::build_document(&mut tx, pid, as_of()).await?;
        let screening = doc["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["key"] == "us.cancer.colorectal"))
            .ok_or_else(|| anyhow::anyhow!("colorectal screening"))?;
        assert_eq!(screening["status"], expected);
        let summary = sheet(&mut tx, pid, as_of()).await?;
        assert_eq!(
            summary["procedures"].as_array().map(Vec::len),
            Some(usize::from(status == "completed"))
        );
    }
    Ok(())
}
