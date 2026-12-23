//! A finding stored before the rule on cited sites (#555) is withheld from the first start on, with the
//! ClinVar events that rest on it, and nothing else in a stored finding can change. All data is made up.

use ownhealth::app::start;
use ownhealth_core::Runtime;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type R = anyhow::Result<()>;

const NAMED_ALERT: &str = "A result you carry changed in ClinVar.";

/// Set the sensitive flag as an earlier version stored it.
async fn stored_as(pool: &PgPool, sensitive: bool) -> R {
    let mut tx = pool.begin().await?;
    for sql in [
        "alter table genome_finding disable trigger genome_finding_lifecycle",
        if sensitive {
            "update genome_finding set sensitive = true"
        } else {
            "update genome_finding set sensitive = false"
        },
        "alter table genome_finding enable trigger genome_finding_lifecycle",
    ] {
        sqlx::query(sql).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The genes whose finding is flagged, in order.
async fn flagged(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("select gene from genome_finding where sensitive order by gene")
            .fetch_all(pool)
            .await?,
    )
}

/// Sam's made-up genome, whose CYP2C19 finding cites its own site and an APOE one.
fn genome() -> Value {
    let mut doc = synthetic::sam_facts();
    for f in doc["facts"].as_array_mut().into_iter().flatten() {
        if f["gene"] == "CYP2C19"
            && let Some(sites) = f["variants"].as_array_mut()
        {
            sites.push(json!({
                "chrom": "chr10", "pos": 94_781_859, "ref": "G", "alt": "A", "rsid": "rs4244285",
                "vrs_id": synthetic::vrs_id("chr10", 94_781_859, "G", "A"), "clinvar_variation_id": 999_005,
                "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
            }));
            sites.push(json!({
                "chrom": "chr19", "pos": 44_908_684, "ref": "T", "alt": "C", "rsid": "rs429358",
                "vrs_id": synthetic::vrs_id("chr19", 44_908_684, "T", "C"),
                "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
            }));
        }
    }
    doc
}

#[tokio::test]
async fn the_first_start_withholds_findings_and_events_stored_before_the_rule() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut s = db.settings(dir.path())?;
    s.run_migrations = true;
    let rt = Runtime::with_pool(s, db.pool.clone())?;
    let profile: Uuid = {
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        let sam = fam.profile("sam");
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, sam, &genome(), &[], name, None).await?;
        sam
    };
    stored_as(&db.pool, false).await?;
    // an event names its finding in `fact_id`, or in `old` alone when an earlier version stored it; the first
    // events of all name none, and are matched by the ClinVar record
    let dataset: Uuid = sqlx::query_scalar("select id from genome_dataset where profile_id = $1")
        .bind(profile)
        .fetch_one(&db.pool)
        .await?;
    let (mixed, other) = (fact_id("pgx", "CYP2C19", "CYP2C19"), fact_id("pgx", "CYP2D6", "CYP2D6"));
    for (variation, in_column, in_old) in [
        (999_001_i64, Some(&mixed), None),
        (999_002, None, Some(&mixed)),
        (999_003, Some(&other), None),
        (999_004, None, None),
        (999_005, None, None),
    ] {
        let event: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) values ($1, $2, $3, \
             'significance_changed', 'CYP2C19', false, false, false, $4, '{\"class\": \"plp\", \"stars\": 2}', \
             '2026-10-05', '2026-10-12', true, $5) returning id",
        )
        .bind(profile)
        .bind(dataset)
        .bind(variation)
        .bind(json!({"class": "vus", "stars": 1, "fact_id": in_old}))
        .bind(in_column)
        .fetch_one(&db.pool)
        .await?;
        // its open alert, worded for a result that is not withheld
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, payload) \
             select household_id, id, 'genome_reinterpretation', 'genome_event', $2, $3 from profile where id = $1",
        )
        .bind(profile)
        .bind(event)
        .bind(json!({"event_id": event, "withheld": false, "unconfirmed": false, "summary": NAMED_ALERT}))
        .execute(&db.pool)
        .await?;
    }

    // the second start finds nothing left to change
    for _ in 0..2 {
        start(&rt).await?.stop().await;
        assert_eq!(flagged(&db.pool).await?, ["CYP2C19"]);
        let events: Vec<i64> =
            sqlx::query_scalar("select variation_id from genome_event where sensitive order by variation_id")
                .fetch_all(&db.pool)
                .await?;
        assert_eq!(events, [999_001, 999_002, 999_005]);
        let alerts: Vec<(i64, bool, String)> = sqlx::query_as(
            "select e.variation_id, (r.payload ->> 'withheld')::boolean, r.payload ->> 'summary' from review_item r \
             join genome_event e on e.id = r.ref_id order by e.variation_id",
        )
        .fetch_all(&db.pool)
        .await?;
        for (variation, withheld, summary) in alerts {
            let hidden = events.contains(&variation);
            assert_eq!(withheld, hidden, "{variation}: {summary}");
            assert_eq!(summary == NAMED_ALERT, !hidden, "{variation}: {summary}");
        }
    }
    Ok(())
}

/// The lifecycle guard lets the flag of a stored finding go up, and refuses every other edit as before.
#[tokio::test]
async fn a_stored_finding_can_only_be_raised_to_sensitive() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    {
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        let name = "genome-facts.json";
        let sam = fam.profile("sam");
        synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, sam, &genome(), &[], name, None).await?;
    }
    stored_as(&db.pool, false).await?;
    for refused in [
        "update genome_finding set sensitive = true, gene = 'OTHER'",
        "update genome_finding set sensitive = true, adult_onset = true",
        "update genome_finding set carrier = true",
    ] {
        let e = sqlx::query(refused).execute(&db.pool).await;
        assert!(
            e.as_ref()
                .is_err_and(|e| e.to_string().contains("clinical rows are immutable")),
            "{refused}: {e:?}"
        );
    }
    let raise = sqlx::query("update genome_finding set sensitive = true")
        .execute(&db.pool)
        .await;
    assert!(raise.is_ok(), "{raise:?}");
    let e = sqlx::query("update genome_finding set sensitive = false")
        .execute(&db.pool)
        .await;
    assert!(
        e.as_ref()
            .is_err_and(|e| e.to_string().contains("clinical rows are immutable")),
        "{e:?}"
    );
    Ok(())
}
