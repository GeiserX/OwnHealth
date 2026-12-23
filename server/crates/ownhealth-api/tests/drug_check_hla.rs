//! An HLA gene has a row per tested marker, and a drug is tied to one marker of the gene. The drug check answers
//! with that one, whatever other markers the file holds. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use ownhealth_rules::check_drug;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

/// The marker CPIC ties to allopurinol.
const OWN: &str = "HLA-B*58:01";
/// Two markers of other drugs. The ids sort one before the row of `OWN` and one after it.
const OTHERS: [&str; 2] = ["HLA-B*57:01", "HLA-B*15:02"];

fn id(marker: &str) -> String {
    fact_id("hla", "HLA-B", marker)
}

fn hla(marker: &str, present: bool) -> Value {
    json!({
        "id": id(marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {
            "alleles": ["HLA-B*58:01", "HLA-B*44:02"],
            "marker": marker,
            "present": present,
            "call_state": if present { "alt" } else { "ref" },
        },
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "medium", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// The answer for allopurinol of an adult whose file holds `facts`, and the source of the row of `OWN`.
async fn allopurinol(facts: &[Value]) -> anyhow::Result<(Value, Option<String>)> {
    allopurinol_of(&[facts]).await
}

/// The same with one file for each list, imported in that order. The source is the one of a positive row.
async fn allopurinol_of(files: &[&[Value]]) -> anyhow::Result<(Value, Option<String>)> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    for (n, facts) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HL-{n}"));
        doc["facts"] = json!(facts);
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &blobs, fam.household_id, alex, &doc, &[], name, None).await?;
    }
    let own = sqlx::query_scalar(
        "select src_id from genome_finding where fact_id = $1 and fact #>> '{value,present}' = 'true'",
    )
    .bind(id(OWN))
    .fetch_optional(&mut *c)
    .await?;
    let out = check_drug(&mut c, alex, "allopurinol", &all_scopes(), "en", None).await?;
    Ok((out, own))
}

/// The phenotype and the source of the HLA-B row in the answer.
fn answer(out: &Value) -> (Option<&str>, Option<&str>) {
    let row = out["pgx"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["gene"] == "HLA-B");
    (
        row.and_then(|r| r["phenotype"].as_str()),
        row.and_then(|r| r["src"].as_str()),
    )
}

#[tokio::test]
async fn a_normal_marker_of_another_drug_does_not_hide_a_positive_one() -> R {
    assert!(
        id(OTHERS[0]) < id(OWN) && id(OWN) < id(OTHERS[1]),
        "one row on each side"
    );
    let mut wrong = Vec::new();
    for other in OTHERS {
        let (out, own) = allopurinol(&[hla(OWN, true), hla(other, false)]).await?;
        assert!(own.is_some());
        if answer(&out).1 != own.as_deref() {
            wrong.push(format!("next to a normal {other}: {}", out["pgx"]));
        }
    }
    assert!(wrong.is_empty(), "the positive {OWN} does not answer: {wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn a_positive_marker_brings_the_recommendation_for_it() -> R {
    let (out, own) = allopurinol(&[hla(OWN, true)]).await?;
    assert!(own.is_some());
    assert_eq!(answer(&out).1, own.as_deref(), "{}", out["pgx"]);
    let quotes: Vec<&str> = out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g["quote"].as_str())
        .collect();
    let snapshot = ownhealth_rules::cpic_snapshot()?;
    let positive: Vec<&str> = snapshot["recommendations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["lookupkey"]["HLA-B"] == "*58:01 positive")
        .filter_map(|r| r["drugrecommendation"].as_str())
        .collect();
    assert_eq!(positive.len(), 1, "CPIC has one text for a positive marker");
    assert_eq!(quotes, positive, "{out}");
    Ok(())
}

/// Two files read the same marker and disagree. The positive one answers, whatever its confidence and whichever
/// file came first, and the answer says that the files disagree.
#[tokio::test]
async fn two_files_that_disagree_on_a_marker_show_the_positive_and_say_so() -> R {
    let mut positive = hla(OWN, true);
    positive["confidence"]["level"] = json!("low");
    let mut normal = hla(OWN, false);
    normal["confidence"]["level"] = json!("high");
    let (positive, normal) = ([positive], [normal]);
    for files in [[&positive[..], &normal[..]], [&normal[..], &positive[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert!(own.is_some());
        assert_eq!(
            answer(&out),
            (Some("HLA-B*58:01 positive"), own.as_deref()),
            "{}",
            out["pgx"]
        );
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    let (out, _) = allopurinol_of(&[&positive, &positive]).await?;
    assert!(!says_disagree(&out), "two files that agree: {}", out["limitations"]);
    let mut unread = hla(OWN, false);
    unread["value"]["call_state"] = json!("no_call");
    let (out, _) = allopurinol_of(&[&positive, &[unread]]).await?;
    assert_eq!(answer(&out).0, Some("HLA-B*58:01 positive"));
    assert!(
        !says_disagree(&out),
        "a marker that was not read: {}",
        out["limitations"]
    );
    Ok(())
}

fn says_disagree(out: &Value) -> bool {
    out["limitations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| l.contains("disagree on HLA-B*58:01"))
}

/// A marker that was not read is not known, never a negative.
#[tokio::test]
async fn a_marker_that_was_not_read_is_not_known() -> R {
    let mut unread = hla(OWN, false);
    unread["value"]["call_state"] = json!("no_call");
    let (out, _) = allopurinol(&[unread, hla(OTHERS[0], false)]).await?;
    assert_eq!(answer(&out), (None, None), "{}", out["pgx"]);
    assert_eq!(out["guidance"], json!([]));
    assert!(
        out["not_assessed"]
            .to_string()
            .contains("HLA-B*58:01: no genome finding on record"),
        "{}",
        out["not_assessed"]
    );
    Ok(())
}

/// A low-confidence or unconfirmed negative HLA call quotes no CPIC text, a low-confidence positive still shows
/// with its text, a higher-confidence negative answers beside a low one, and any positive beside a low negative
/// keeps the disagreement note.
#[tokio::test]
async fn a_low_confidence_negative_does_not_reassure_and_a_positive_still_shows() -> R {
    let want = "HLA-B*58:01: this result comes from a low-confidence source and does not count as a negative result";
    for level in ["low", "unconfirmed"] {
        let mut neg = hla(OWN, false);
        neg["confidence"]["level"] = json!(level);
        let (out, _) = allopurinol(&[neg]).await?;
        assert_eq!(answer(&out), (None, None), "{level}: {}", out["pgx"]);
        assert_eq!(out["guidance"], json!([]), "{level}: {}", out["guidance"]);
        assert!(
            out["not_assessed"].to_string().contains(want),
            "{level}: {}",
            out["not_assessed"]
        );
    }
    let mut low_pos = hla(OWN, true);
    low_pos["confidence"]["level"] = json!("low");
    let (out, own) = allopurinol(&[low_pos.clone()]).await?;
    assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
    assert_eq!(out["pgx"][0]["confidence"], json!("low"));
    assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));

    let mut low_neg = hla(OWN, false);
    low_neg["confidence"]["level"] = json!("low");
    let med_neg = hla(OWN, false);
    let (low_neg_file, med_neg_file) = ([low_neg.clone()], [med_neg]);
    for files in [
        [&low_neg_file[..], &med_neg_file[..]],
        [&med_neg_file[..], &low_neg_file[..]],
    ] {
        let (out, _) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out).0, Some("HLA-B*58:01 negative"), "{}", out["pgx"]);
        assert_eq!(out["pgx"][0]["confidence"], json!("medium"));
        assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));
        assert!(!says_disagree(&out));
    }

    let (low_pos_file, low_neg_file) = ([low_pos], [low_neg]);
    for files in [
        [&low_pos_file[..], &low_neg_file[..]],
        [&low_neg_file[..], &low_pos_file[..]],
    ] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        assert_eq!(out["pgx"][0]["confidence"], json!("low"));
        assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    Ok(())
}
