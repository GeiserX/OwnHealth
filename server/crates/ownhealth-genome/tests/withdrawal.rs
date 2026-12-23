//! A person withdraws one genome finding known to be wrong: it leaves every read, keeps its reason,
//! survives a re-import of the same file, and comes back when restored.

mod common;

use chrono::Utc;
use common::{R, env};
use ownhealth_core::Error;
use ownhealth_genome::findings::visible_rows;
use ownhealth_genome::withdrawal::{list_withdrawn, restore, withdraw};
use ownhealth_genome::{FindingsQuery, Gate, list_findings_typed, pgx_for_drug};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

fn open() -> Gate {
    Gate::new(true, false)
}

async fn fact_ids(conn: &mut PgConnection, p: Uuid) -> anyhow::Result<Vec<String>> {
    let q = FindingsQuery {
        min_evidence: Some("E4"),
        ..Default::default()
    };
    let found = list_findings_typed(conn, p, &open(), &q).await?;
    Ok(found
        .findings
        .iter()
        .map(|f| f["id"].as_str().unwrap_or_default().to_string())
        .collect())
}

/// The fact id of Alex's finding in `gene`.
fn id_of(facts: &Value, gene: &str) -> String {
    facts["facts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["gene"] == gene)
        .and_then(|f| f["id"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn a_withdrawn_finding_leaves_every_read_and_comes_back_on_restore() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (_, facts, _) = e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let cyp = id_of(&facts, "CYP2C19");
    assert!(fact_ids(&mut c, alex).await?.contains(&cyp));
    let cites = |drug: &[Value]| drug.iter().any(|g| g["fact_id"] == cyp.as_str());
    assert!(
        cites(&pgx_for_drug(&mut c, alex, "clopidogrel", None).await?),
        "the drug check reads it before"
    );
    let before = Utc::now();

    let out = withdraw(&mut c, alex, &cyp, "  Sanger sequencing did not confirm it ", None).await?;
    assert_eq!(out["reason"], "Sanger sequencing did not confirm it");
    let first = out["withdrawal_id"]
        .as_str()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .unwrap_or_default();
    assert!(!fact_ids(&mut c, alex).await?.contains(&cyp), "the table and MCP");
    assert!(
        !visible_rows(&mut c, alex, None).await?.iter().any(|r| r.fact_id == cyp),
        "the gene grid, the couple screen and lookups read these rows"
    );
    assert!(
        !cites(&pgx_for_drug(&mut c, alex, "clopidogrel", None).await?),
        "the drug check"
    );
    // A read as of an instant before the withdrawal still sees what was then on file.
    assert!(
        visible_rows(&mut c, alex, Some(before))
            .await?
            .iter()
            .any(|r| r.fact_id == cyp)
    );

    let (listed, hidden) = list_withdrawn(&mut c, alex, false, |_| false).await?;
    assert_eq!(hidden, 0);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["fact_id"], cyp.as_str());
    assert_eq!(listed[0]["gene"], "CYP2C19");
    assert_eq!(listed[0]["reason"], "Sanger sequencing did not confirm it");
    let (_, hidden) = list_withdrawn(&mut c, alex, false, |_| true).await?;
    assert_eq!(hidden, 1, "a withheld finding is counted, not listed");

    // Twice is a conflict; an unknown id is not found.
    assert!(matches!(
        withdraw(&mut c, alex, &cyp, "again", None).await,
        Err(Error::Lifecycle(_))
    ));
    assert!(matches!(
        withdraw(&mut c, alex, "f_00000000000000ff", "no such finding", None).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        withdraw(&mut c, alex, &cyp, "   ", None).await,
        Err(Error::Invalid(_))
    ));
    // Another profile cannot withdraw Alex's finding by its id.
    assert!(matches!(
        withdraw(&mut c, e.profile("sam"), &cyp, "not mine", None).await,
        Err(Error::NotFound(_))
    ));

    assert_eq!(listed[0]["withdrawal_id"], first.to_string().as_str());

    restore(&mut c, alex, &cyp, first, None).await?;
    assert!(fact_ids(&mut c, alex).await?.contains(&cyp));
    assert!(list_withdrawn(&mut c, alex, false, |_| false).await?.0.is_empty());
    assert!(matches!(
        restore(&mut c, alex, &cyp, first, None).await,
        Err(Error::NotFound(_))
    ));
    // It can be withdrawn again after a restore; the history keeps both. A restore that names the
    // first withdrawal, reviewed before, does not end the second.
    withdraw(&mut c, alex, &cyp, "withdrawn again", None).await?;
    assert!(matches!(
        restore(&mut c, alex, &cyp, first, None).await,
        Err(Error::Lifecycle(_))
    ));
    assert!(!fact_ids(&mut c, alex).await?.contains(&cyp), "still withdrawn");
    let n: i64 =
        sqlx::query_scalar("select count(*) from genome_finding_withdrawal where profile_id = $1 and fact_id = $2")
            .bind(alex)
            .bind(&cyp)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(n, 2);
    Ok(())
}

#[tokio::test]
async fn a_reimport_of_the_same_file_keeps_the_finding_withdrawn() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (_, facts, _) = e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let cyp = id_of(&facts, "CYP2C19");
    withdraw(&mut c, alex, &cyp, "lab artefact", None).await?;
    // OwnGenome run again: the same deterministic fact ids, a new dataset.
    e.alex_genome(&mut c).await?;
    assert!(!fact_ids(&mut c, alex).await?.contains(&cyp));
    let (listed, _) = list_withdrawn(&mut c, alex, false, |_| false).await?;
    assert_eq!(listed.len(), 1, "listed once, from the newest source");
    Ok(())
}
