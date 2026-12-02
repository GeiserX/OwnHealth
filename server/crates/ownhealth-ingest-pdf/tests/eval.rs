//! The v0.1 lab-import exit criteria on the whole synthetic eval set (ROADMAP v0.1, ingestion.md 13).
//!
//! Two runs: with the catalog stand-in normalizer (lane B's pipeline alone; every gate strict), and
//! with lane A's real normalizer (the system as it ships; no false auto-accept allowed). The
//! normalizer hook is process-wide, so the two runs take turns.
mod support;

use support::env::{env, fake_normalizer};
use support::evaluate::{SlipResult, Totals, evaluate, report, totals};
use support::generate;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The results, the totals and the derivation versions of the committed observations (which
/// normalizer actually ran).
async fn run() -> anyhow::Result<(Vec<SlipResult>, Totals, Vec<String>)> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let results = evaluate(&mut c, &e.blobs, &generate::all_slips()).await?;
    let tot = totals(&results);
    println!("{}{}", report(&results), serde_json::to_string_pretty(&tot)?);
    let versions: Vec<String> = sqlx::query_scalar("select distinct derivation_version from observation order by 1")
        .fetch_all(&mut *c)
        .await?;
    Ok((results, tot, versions))
}

fn gates(results: &[SlipResult], tot: &Totals) {
    assert!(tot.slips == 41 && tot.row_f1 >= 0.97, "{tot:?}");
    assert_eq!(tot.false_auto_accepts, 0, "{}", report(results));
    assert_eq!(tot.dropped, 0, "{}", report(results));
    assert_eq!(tot.auto_with_page_bbox, tot.auto_accepted);
    let ln = results
        .iter()
        .find(|r| r.slip == "es-labnorte-3p")
        .expect("the LabNorte report");
    assert!(ln.auto as f64 / ln.truth as f64 >= 0.98, "{ln:?}");
    assert_eq!(ln.auto_with_bbox, ln.auto);
}

#[tokio::test]
async fn exit_criteria_with_the_stand_in_normalizer() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    fake_normalizer();
    let (results, tot, versions) = run().await?;
    assert_eq!(versions, [support::fake_normalize::VERSION]);
    gates(&results, &tot);
    Ok(())
}

#[tokio::test]
async fn exit_criteria_with_lane_a() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    ownhealth_ingest_pdf::use_normalizer(None);
    let (results, tot, versions) = run().await?;
    assert!(
        !versions.is_empty() && !versions.iter().any(|v| v == support::fake_normalize::VERSION),
        "{versions:?}"
    );
    gates(&results, &tot);
    Ok(())
}

#[tokio::test]
async fn a_final_titre_with_a_changed_range_supersedes_the_preliminary_result() -> anyhow::Result<()> {
    use ownhealth_core::review::accept;
    use ownhealth_ingest_pdf::import_pdf;
    use support::env::{items, obs, uuid};

    let _turn = TURN.lock().await;
    ownhealth_ingest_pdf::use_normalizer(None);
    let e = env().await?;
    let mut conn = e.conn().await?;
    let layout = generate::Layout {
        lab: "LabNorte".into(),
        status: "preliminary",
        sample: "TITRE-1".into(),
        analytes: vec!["glucose", "hemoglobin", "creatinine"],
        ..generate::Layout::new("preliminary-titre", "es")
    };
    let pdf_with_titre = |layout: &generate::Layout, value: &str, range: &str| {
        generate::render(
            layout,
            Some(&|w, _, y| {
                w.plain(layout.xs[0], y, "ANA sintético");
                w.plain(layout.xs[1], y, value);
                w.plain(layout.xs[3], y, range);
            }),
        )
        .0
    };
    let first = pdf_with_titre(&layout, "1/160", "<1/80");
    let preliminary = e.store_pdf(&mut conn, &first, "preliminary.pdf").await?;
    import_pdf(&mut conn, &e.blobs, preliminary, false).await?;
    let original = obs(&mut conn, preliminary)
        .await?
        .into_iter()
        .find(|r| r["printed_value"] == "1/160");
    let old_id = if let Some(row) = original {
        uuid(&row["id"])
    } else {
        let review = items(&mut conn, preliminary, None)
            .await?
            .into_iter()
            .find(|r| r["payload"]["observation"]["printed_value"] == "1/160")
            .ok_or_else(|| anyhow::anyhow!("no preliminary titre candidate"))?;
        accept(&mut conn, uuid(&review["id"]), e.fam.user("alex"), None).await?[0]
    };
    let original = ownhealth_core::observations::get_observation(&mut conn, old_id)
        .await?
        .expect("preliminary titre");
    assert_eq!(original.printed_ref_range.as_deref(), Some("<1/80"));
    assert_eq!(original.interpretation.as_deref(), Some("A"));
    assert_eq!(original.status, "provisional");

    let layout = generate::Layout {
        status: "final",
        ..layout
    };
    let last = pdf_with_titre(&layout, "1:160", "<=1/160");
    let final_report = e.store_pdf(&mut conn, &last, "final.pdf").await?;
    import_pdf(&mut conn, &e.blobs, final_report, false).await?;
    let review = items(&mut conn, final_report, Some("amended_report"))
        .await?
        .into_iter()
        .find(|r| r["observation_id"] == old_id.to_string())
        .ok_or_else(|| anyhow::anyhow!("the changed titre range must be routed as an amendment"))?;
    let updated_id = accept(&mut conn, uuid(&review["id"]), e.fam.user("alex"), None).await?[0];
    let updated = ownhealth_core::observations::get_observation(&mut conn, updated_id)
        .await?
        .expect("final titre");
    assert_eq!(updated.supersedes, Some(old_id));
    assert_eq!(updated.status, "current");
    assert_eq!(updated.printed_ref_range.as_deref(), Some("<=1/160"));
    assert_eq!(updated.interpretation.as_deref(), Some("N"));
    Ok(())
}
