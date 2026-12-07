//! Typed values: a typed LOINC drives the derived layer like a received code (`tests/imports/test_manual.py`).

mod common;

use chrono::{FixedOffset, TimeZone};
use common::{Env, R, family};
use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
use rust_decimal::Decimal;

#[tokio::test]
async fn a_typed_loinc_sets_the_alias_group() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let at = FixedOffset::east_opt(0)
        .and_then(|z| z.with_ymd_and_hms(2026, 6, 2, 9, 0, 0).single())
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    let committed = add_manual_observation(
        &mut tx,
        &ManualObservation {
            profile_id: fam.profile("alex"),
            user_id: fam.user("alex"),
            name: "VNDR-FERR home kit",
            value: "85",
            unit: Some("ng/mL"),
            effective_at: at,
            note: None,
            category: None,
            loinc: Some("2276-4"),
            value_code: None,
            corrects: None,
            reason: None,
        },
    )
    .await?;
    let (loinc, group, canonical, unit): (Option<String>, String, Option<Decimal>, Option<String>) =
        sqlx::query_as("select loinc, alias_group, value_canonical, unit_canonical from observation where id = $1")
            .bind(committed.id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!((loinc.as_deref(), group.as_str()), (Some("2276-4"), "ferritin"));
    assert!(canonical.is_some() && unit.is_some());
    Ok(())
}

async fn seeded_row(
    tx: &mut sqlx::PgConnection,
    fam: &ownhealth_core::demo::Family,
    fields: serde_json::Value,
) -> anyhow::Result<uuid::Uuid> {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let mut row = serde_json::json!({
        "profile_id": fam.profile("alex"), "category": "laboratory", "source_kind": "clinical",
        "alias_group": "synthetic", "derivation_version": "test", "effective_at": "2026-03-01T00:00:00Z"
    });
    if let (Some(row), Some(extra)) = (row.as_object_mut(), fields.as_object()) {
        row.extend(extra.clone());
    }
    let committed = commit_observation(
        tx,
        &ObservationIn::from_json(row)?,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:structured-correction".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    Ok(committed.id)
}

fn march_first() -> anyhow::Result<chrono::DateTime<FixedOffset>> {
    FixedOffset::east_opt(0)
        .and_then(|z| z.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).single())
        .ok_or_else(|| anyhow::anyhow!("date"))
}

#[tokio::test]
async fn a_structured_correction_keeps_the_report_and_its_sensitivity() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?;
    let document: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, language) \
         values ($1, $2, $3, 'informe.pdf', 'application/pdf', 10, 'lab_report', 'es') returning id",
    )
    .bind(fam.household_id)
    .bind(fam.profile("alex"))
    .bind(vec![9u8; 32])
    .fetch_one(&mut *tx)
    .await?;
    // no stored bounds: in a Spanish report with a count unit "<1.234" is "<1234", so 6 is normal;
    // read in English it would be "<1.234" and 6 would be high
    let original = seeded_row(
        &mut tx,
        &fam,
        serde_json::json!({
            "document_id": document, "printed_name": "Synthetic count", "printed_value": "5", "value_num": "5",
            "printed_unit": "/uL", "printed_ref_range": "<1.234", "interpretation": "N",
            "sensitivity": ["reproductive"]
        }),
    )
    .await?;
    let committed = add_manual_observation(
        &mut tx,
        &ManualObservation {
            profile_id: fam.profile("alex"),
            user_id: fam.user("alex"),
            name: "Synthetic count",
            value: "6",
            unit: Some("/uL"),
            effective_at: march_first()?,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: Some(original),
            reason: Some("Synthetic correction"),
        },
    )
    .await?;
    let (doc, sensitivity, interpretation): (Option<uuid::Uuid>, Vec<String>, Option<String>) =
        sqlx::query_as("select document_id, sensitivity, interpretation from observation where id = $1")
            .bind(committed.id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(doc, Some(document));
    assert_eq!(sensitivity, vec!["reproductive".to_string()]);
    assert_eq!(interpretation.as_deref(), Some("N"));
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?,
        0
    );
    Ok(())
}

/// ref_low, ref_high, ref_applies, printed_ref_range, value_code
type RangeRow = (
    Option<Decimal>,
    Option<Decimal>,
    Option<serde_json::Value>,
    Option<String>,
    Option<String>,
);

#[tokio::test]
async fn a_coded_correction_inherits_no_numeric_range() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let original = seeded_row(
        &mut tx,
        &fam,
        serde_json::json!({
            "category": "survey", "printed_name": "Tabaquismo", "printed_value": "10", "value_num": "10",
            "printed_ref_range": "<14", "ref_high": "14", "interpretation": "N"
        }),
    )
    .await?;
    let committed = add_manual_observation(
        &mut tx,
        &ManualObservation {
            profile_id: fam.profile("alex"),
            user_id: fam.user("alex"),
            name: "Tabaquismo",
            value: "Nunca ha fumado",
            unit: None,
            effective_at: march_first()?,
            note: None,
            category: Some("survey"),
            loinc: Some("72166-2"),
            value_code: Some("266919005"),
            corrects: Some(original),
            reason: Some("Synthetic correction"),
        },
    )
    .await?;
    let (low, high, applies, printed, code): RangeRow = sqlx::query_as(
        "select ref_low, ref_high, ref_applies, printed_ref_range, value_code from observation where id = $1",
    )
    .bind(committed.id)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(code.as_deref(), Some("266919005"));
    assert_eq!((low, high, applies, printed), (None, None, None, None));
    Ok(())
}

#[derive(serde::Deserialize)]
struct GrammarVectors {
    values: Vec<(String, Option<String>, Option<String>)>,
    reference_ranges: Vec<(String, bool)>,
}

fn grammar_vectors() -> GrammarVectors {
    serde_json::from_str(include_str!("../../../../fixtures/manual-result-grammar.json"))
        .expect("shared manual result grammar vectors")
}

#[test]
fn manual_reference_ranges_match_the_shared_grammar_vectors() {
    for (raw, valid) in grammar_vectors().reference_ranges {
        assert_eq!(ownhealth_normalize::parse_manual_range(&raw).is_some(), valid, "{raw}");
    }
}

#[test]
fn manual_values_match_the_shared_grammar_vectors() {
    use ownhealth_ingest_structured::manual::{ManualValueKind, parse_manual_value};
    for (raw, kind, comparator) in grammar_vectors().values {
        let got = parse_manual_value(&raw, None);
        let (actual_kind, actual_cmp) = match got {
            Ok(ManualValueKind::Numeric { comparator, .. }) => (Some("number"), comparator),
            Ok(ManualValueKind::Titre { comparator, .. }) => (Some("titre"), comparator),
            Ok(ManualValueKind::Qualitative { .. }) => (Some("qualitative"), None),
            Err(_) => (None, None),
        };
        assert_eq!(
            (actual_kind, actual_cmp),
            (kind.as_deref(), comparator.as_deref()),
            "{raw}"
        );
    }
}

#[test]
fn manual_value_length_is_limited_before_parsing() {
    use ownhealth_ingest_structured::manual::{MANUAL_RESULT_MAX_LENGTH, parse_manual_value};
    let wrapped = format!("{}Negativo", "(".repeat(MANUAL_RESULT_MAX_LENGTH - "Negativo".len()));
    assert!(parse_manual_value(&wrapped, None).is_ok());
    assert!(parse_manual_value(&format!("({wrapped}"), None).is_err());
    assert!(parse_manual_value(&format!("{wrapped} "), None).is_err());
}

/// An unmapped name is grouped with its report's lab, so a hand correction that stays on the
/// report keeps the lab in its group, as the import and rederive do.
#[tokio::test]
async fn a_hand_correction_keeps_the_report_lab_in_an_unmapped_group() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?;
    let document: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, language, provider_name) \
         values ($1, $2, $3, 'informe.pdf', 'application/pdf', 10, 'lab_report', 'es', 'LabNorte') returning id",
    )
    .bind(fam.household_id)
    .bind(fam.profile("alex"))
    .bind(vec![7u8; 32])
    .fetch_one(&mut *tx)
    .await?;
    let original = seeded_row(
        &mut tx,
        &fam,
        serde_json::json!({
            "document_id": document, "printed_name": "Synthetic rare factor", "printed_value": "5",
            "value_num": "5", "printed_unit": "U/L", "alias_group": "synthetic_rare_factor@labnorte"
        }),
    )
    .await?;
    let committed = add_manual_observation(
        &mut tx,
        &ManualObservation {
            profile_id: fam.profile("alex"),
            user_id: fam.user("alex"),
            name: "Synthetic rare factor",
            value: "6",
            unit: Some("U/L"),
            effective_at: march_first()?,
            note: None,
            category: None,
            loinc: None,
            value_code: None,
            corrects: Some(original),
            reason: Some("Synthetic correction"),
        },
    )
    .await?;
    let group: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(committed.id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(group, "synthetic_rare_factor@labnorte");
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(fam.profile("alex")), None).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_repeat_inserts_a_new_reading_with_its_own_note() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let at = FixedOffset::east_opt(3600)
        .and_then(|z| z.with_ymd_and_hms(2026, 3, 2, 8, 30, 0).single())
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    let entry = ManualObservation {
        profile_id: fam.profile("alex"),
        user_id: fam.user("alex"),
        name: "Synthetic marker",
        value: "4,2",
        unit: Some("mg/dL"),
        effective_at: at,
        note: None,
        category: None,
        loinc: None,
        value_code: None,
        corrects: None,
        reason: None,
    };
    let first = add_manual_observation(&mut tx, &entry).await?;
    let second = add_manual_observation(
        &mut tx,
        &ManualObservation {
            note: Some("Synthetic note on the second entry"),
            ..entry
        },
    )
    .await?;
    let current: i64 = sqlx::query_scalar(
        "select count(*) from observation where profile_id = $1 and printed_name = 'Synthetic marker' and status = 'current'",
    )
    .bind(fam.profile("alex"))
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(current, 2);
    assert_ne!(second.id, first.id);
    let links: Vec<String> = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(first.id)
        .fetch_all(&mut *tx)
        .await?;
    assert!(links.is_empty());
    let (attach_to, src_id): (String, String) =
        sqlx::query_as("select attach_to, src_id from note where body = 'Synthetic note on the second entry'")
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(attach_to, second.src_id);
    assert_eq!(src_id, second.src_id);
    Ok(())
}

#[tokio::test]
async fn a_typed_value_is_stored_current_when_its_match_is_provisional() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let at = FixedOffset::east_opt(3600)
        .and_then(|z| z.with_ymd_and_hms(2026, 3, 2, 8, 30, 0).single())
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    let entry = ManualObservation {
        profile_id: fam.profile("alex"),
        user_id: fam.user("alex"),
        name: "Synthetic marker",
        value: "4,2",
        unit: Some("mg/dL"),
        effective_at: at,
        note: None,
        category: None,
        loinc: None,
        value_code: None,
        corrects: None,
        reason: None,
    };
    let first = add_manual_observation(&mut tx, &entry).await?;
    // rows are immutable; the test bypasses the trigger to plant a provisional row, then restores it
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set status = 'provisional' where id = $1")
        .bind(first.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *tx)
        .await?;
    let second = add_manual_observation(&mut tx, &entry).await?;
    assert_ne!(second.id, first.id);
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(second.id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "current");
    Ok(())
}

#[tokio::test]
async fn a_typed_value_at_midnight_with_no_time_is_kept_twice() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    // this writer states no precision, so a midnight UTC instant is a date with no time
    let at = FixedOffset::east_opt(0)
        .and_then(|z| z.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).single())
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    let entry = ManualObservation {
        profile_id: fam.profile("alex"),
        user_id: fam.user("alex"),
        name: "Synthetic marker",
        value: "4,2",
        unit: Some("mg/dL"),
        effective_at: at,
        note: None,
        category: None,
        loinc: None,
        value_code: None,
        corrects: None,
        reason: None,
    };
    let first = add_manual_observation(&mut tx, &entry).await?;
    let second = add_manual_observation(&mut tx, &entry).await?;
    assert_ne!(second.id, first.id);
    Ok(())
}

#[tokio::test]
async fn correcting_an_exact_observation_keeps_precision_and_offset() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let at = chrono::DateTime::parse_from_rfc3339("2025-06-15T00:30:00+01:00")?;
    let orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: fam.profile("alex"),
            category: "laboratory".into(),
            source_kind: "self_reported".into(),
            printed_name: "Synthetic exact marker".into(),
            printed_value: "5.0".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(rust_decimal::Decimal::new(50, 1)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_exact_marker".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(rust_decimal::Decimal::new(50, 1)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: None,
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(fam.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let corrected = add_manual_observation(
        &mut tx,
        &ManualObservation {
            profile_id: fam.profile("alex"),
            user_id: fam.user("alex"),
            name: "Synthetic exact marker",
            value: "5.2",
            unit: Some("mg/dL"),
            effective_at: at,
            note: None,
            category: Some("laboratory"),
            loinc: None,
            value_code: None,
            corrects: Some(orig.id),
            reason: Some("typo"),
        },
    )
    .await?;
    let saved = get_observation(&mut tx, corrected.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
    assert_eq!(saved.precision(), EffectivePrecision::Exact);
    assert_eq!(saved.effective_offset_minutes, Some(60));
    assert_eq!(saved.effective_date, chrono::NaiveDate::from_ymd_opt(2025, 6, 15));
    Ok(())
}

#[tokio::test]
async fn structured_correction_surfaces_failed_range_check_without_rejecting() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::add_manual_observation_with_warnings;

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let pid = fam.profile("alex");
    sqlx::query("update profile set sex_at_birth = null where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    let at = chrono::DateTime::parse_from_rfc3339("2025-06-15T12:00:00Z")?;
    let orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic sexed marker".into(),
            printed_value: "18".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some("Men: 10 - 20; Women: 15 - 25".into()),
            printed_flag: None,
            value_num: Some(rust_decimal::Decimal::from(18)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(rust_decimal::Decimal::from(10)),
            ref_high: Some(rust_decimal::Decimal::from(20)),
            ref_applies: Some(serde_json::json!({"sex": "male"})),
            specimen: None,
            loinc: None,
            alias_group: "synthetic_sexed_marker".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(rust_decimal::Decimal::from(18)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: Some("N".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(fam.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let res = add_manual_observation_with_warnings(
        &mut tx,
        &ManualObservation {
            profile_id: pid,
            user_id: fam.user("alex"),
            name: "Synthetic sexed marker",
            value: "19",
            unit: Some("mg/dL"),
            effective_at: at,
            note: None,
            category: Some("laboratory"),
            loinc: None,
            value_code: None,
            corrects: Some(orig.id),
            reason: Some("typo"),
        },
    )
    .await?;
    assert!(
        res.warnings
            .iter()
            .any(|c| !c.ok && c.reason.as_deref() == Some("range_parse")),
        "expected non-blocking range_parse warning: {:?}",
        res.warnings
    );
    let saved = get_observation(&mut tx, res.committed.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved row"))?;
    assert_eq!(saved.ref_low, Some(rust_decimal::Decimal::from(10)));
    assert_eq!(saved.ref_high, Some(rust_decimal::Decimal::from(20)));
    assert_eq!(saved.ref_applies, Some(serde_json::json!({"sex": "male"})));
    Ok(())
}
