//! A positive HLA marker shows in the gene grid, on the medication badge of the home page and on the doctor summary,
//! as in the drug check (#574). All data is made up.

use ownhealth_api::routes::genome;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, all_scopes};
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

type R = anyhow::Result<()>;

/// The marker CPIC ties to allopurinol, the one it ties to abacavir, and one it ties to carbamazepine.
const OWN: &str = "HLA-B*58:01";
const ABACAVIR: &str = "HLA-B*57:01";
const CARBAMAZEPINE: &str = "HLA-B*15:02";

fn hla(marker: &str, present: bool, confidence: &str) -> Value {
    json!({
        "id": fact_id("hla", "HLA-B", marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {
            "alleles": [],
            "marker": marker,
            "present": present,
            "call_state": if present { "alt" } else { "ref" },
        },
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": confidence, "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// The same as a PGx row: every marker of the gene then has the same fact id.
fn pgx(marker: &str, present: bool, confidence: &str) -> Value {
    let mut row = hla(marker, present, confidence);
    row["id"] = json!(fact_id("pgx", "HLA-B", "HLA-B"));
    row["category"] = json!("pgx");
    row
}

/// What a person reads about the genome of `slug`, who takes three medicines with an HLA marker.
struct Views {
    /// The HLA-B box.
    grid: Value,
    /// The medication strip of the home page.
    medications: Value,
    /// The genome card of the home page.
    home: Value,
    /// The genome rows of the doctor summary.
    summary: Value,
    /// The sources that the audit entry of the Genome page names.
    audited: Vec<String>,
    /// The source of the stored row that says `present: true`.
    positive: Option<String>,
    /// The sources of the stored rows that say `present: false` of [`OWN`].
    negatives: Vec<String>,
}

impl Views {
    fn badge(&self, medicine: &str) -> &Value {
        self.medications
            .as_array()
            .and_then(|m| m.iter().find(|m| m["name"] == medicine))
            .map(|m| &m["pgx"])
            .unwrap_or_else(|| panic!("no {medicine} in {}", self.medications))
    }

    fn src(&self) -> Value {
        json!(self.positive)
    }

    /// Everything but the audit, as one text.
    fn text(&self) -> String {
        format!("{} {} {} {}", self.grid, self.medications, self.home, self.summary)
    }
}

/// One file for each list of facts, imported in that order. `ticked`: the owner ticked the sensitive findings for
/// the print. The switch for sensitive results stays off.
async fn views(slug: &str, files: &[Vec<Value>], ticked: bool) -> anyhow::Result<Views> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let who = fam.profile(slug);
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(who);
    src.actor_kind = "system".into();
    for name in ["Allopurinol", "Abacavir", "Carbamazepine"] {
        let med = RecordIn::from_json(
            "medication",
            json!({"profile_id": who, "name": name, "started": "2026-04-01"}),
        )?;
        add_record(&mut c, &med, &SrcRef::New(src.clone()), RecordOptions::new("person")).await?;
    }
    for (n, facts) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HV-{n}"));
        doc["facts"] = json!(facts);
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, who, &doc, &[], name, None).await?;
    }
    let positive = sqlx::query_scalar("select src_id from genome_finding where fact #>> '{value,present}' = 'true'")
        .fetch_optional(&mut *c)
        .await?;
    let negatives = sqlx::query_scalar(
        "select src_id from genome_finding where fact #>> '{value,present}' = 'false' and fact #>> '{value,marker}' = $1",
    )
    .bind(OWN)
    .fetch_all(&mut *c)
    .await?;
    let day = chrono::Utc::now().date_naive();
    let home = ownhealth_rules::dashboard(&mut c, who, day, "en", &all_scopes()).await?;
    let opts = ownhealth_rules::summary::Options {
        lang: "en".into(),
        specialty: "gp".into(),
        sensitive_open: ticked,
        as_of: day,
    };
    let sheet = ownhealth_rules::summary::build(&mut c, who, &all_scopes(), &opts).await?;
    drop(c);
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let page = genome::overview(&rt, &person, slug, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let grid = page["pgx_grid"]
        .as_array()
        .and_then(|g| g.iter().find(|r| r["gene"] == "HLA-B"))
        .cloned()
        .unwrap_or_default();
    let audited: Option<Vec<String>> = sqlx::query_scalar(
        "select src_ids from audit_event where profile_id = $1 and tool = 'GET /api/profiles/{p}/genome' order by id desc limit 1",
    )
    .bind(who)
    .fetch_one(&db.pool)
    .await?;
    Ok(Views {
        grid,
        medications: home["medications"].clone(),
        home: home["genome"].clone(),
        summary: sheet["genome"].clone(),
        audited: audited.unwrap_or_default(),
        positive,
        negatives,
    })
}

struct Case {
    name: &'static str,
    files: Vec<Vec<Value>>,
    /// The markers of the HLA-B box.
    markers: Value,
    /// The files disagree on `OWN`.
    conflict: bool,
}

/// Files that hold a positive `OWN` without a phenotype.
fn cases() -> Vec<Case> {
    let alone = json!([{"marker": OWN, "present": true}]);
    let both = json!([{"marker": OWN, "present": true}, {"marker": OWN, "present": false}]);
    let other = json!([{"marker": OWN, "present": true}, {"marker": ABACAVIR, "present": false}]);
    let mut out = Vec::new();
    let mut add = |name, files, markers: &Value, conflict| {
        out.push(Case {
            name,
            files,
            markers: markers.clone(),
            conflict,
        });
    };
    add("category hla", vec![vec![hla(OWN, true, "medium")]], &alone, false);
    add("category pgx", vec![vec![pgx(OWN, true, "medium")]], &alone, false);
    let (yes, no) = (vec![hla(OWN, true, "low")], vec![hla(OWN, false, "high")]);
    add("hla, then a negative", vec![yes.clone(), no.clone()], &both, true);
    add("hla, after a negative", vec![no, yes], &both, true);
    let (yes, no) = (vec![pgx(OWN, true, "low")], vec![pgx(OWN, false, "high")]);
    add("pgx, then a negative", vec![yes.clone(), no.clone()], &both, true);
    add("pgx, after a negative", vec![no, yes.clone()], &both, true);
    // the other marker has the same fact id
    let no = vec![pgx(ABACAVIR, false, "high")];
    add("pgx, then another marker", vec![yes.clone(), no.clone()], &other, false);
    add("pgx, after another marker", vec![no, yes], &other, false);
    out
}

#[tokio::test]
async fn the_grid_shows_a_positive_marker() -> R {
    let mut wrong = Vec::new();
    for case in cases() {
        let v = views("alex", &case.files, false).await?;
        assert!(v.positive.is_some());
        let shown = v.grid["status"] == "found"
            && v.grid["markers"] == case.markers
            && v.grid["actionable"] == true
            && v.grid["src"] == v.src();
        if !shown {
            wrong.push(format!("{}: {}", case.name, v.grid));
        }
        let audited = v.positive.as_ref().is_some_and(|s| v.audited.contains(s));
        if !audited {
            wrong.push(format!("{}: the source is not audited", case.name));
        }
        // the box shows both results then
        if case.conflict && (v.negatives.is_empty() || !v.negatives.iter().all(|s| v.audited.contains(s))) {
            wrong.push(format!("{}: the other result is not audited", case.name));
        }
    }
    assert!(wrong.is_empty(), "the box does not show {OWN}: {wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn the_medication_badge_shows_a_positive_marker() -> R {
    let mut wrong = Vec::new();
    for case in cases() {
        let v = views("alex", &case.files, false).await?;
        let badge = v.badge("Allopurinol");
        let says_conflict = badge["text"]
            .as_str()
            .is_some_and(|t| t.contains("disagree on HLA-B*58:01"));
        if badge["label"] != "HLA-B*58:01 positive" || badge["src"] != v.src() || says_conflict != case.conflict {
            wrong.push(format!("{}: {badge}", case.name));
        }
        if !v.home["chips"].to_string().contains("HLA-B*58:01 positive") {
            wrong.push(format!("{}: genome card {}", case.name, v.home));
        }
        for medicine in ["Abacavir", "Carbamazepine"] {
            assert_eq!(v.badge(medicine), &Value::Null, "{}: {medicine}", case.name);
        }
    }
    assert!(wrong.is_empty(), "allopurinol does not show {OWN}: {wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn the_doctor_summary_shows_a_positive_marker() -> R {
    let mut wrong = Vec::new();
    for case in cases() {
        let v = views("alex", &case.files, false).await?;
        let rows = v.summary.as_array().cloned().unwrap_or_default();
        let shown = rows.len() == 1
            && rows[0]["title"] == "HLA-B*58:01 positive"
            && rows[0]["src"] == json!([v.src()])
            && rows[0]["note"].to_string().contains("disagree on HLA-B*58:01") == case.conflict;
        if !shown {
            wrong.push(format!("{}: {}", case.name, v.summary));
        }
    }
    assert!(wrong.is_empty(), "the summary does not show {OWN} once: {wrong:#?}");
    Ok(())
}

/// A positive marker lights only the medicine CPIC ties to it, with a phenotype or without one.
#[tokio::test]
async fn another_positive_marker_does_not_light_allopurinol() -> R {
    let plain = hla(CARBAMAZEPINE, true, "medium");
    let mut named = pgx(CARBAMAZEPINE, true, "medium");
    named["value"]["phenotype"] = json!("HLA-B*15:02 positive");
    for fact in [named, plain] {
        let v = views("alex", &[vec![fact]], false).await?;
        for medicine in ["Allopurinol", "Abacavir"] {
            assert_eq!(v.badge(medicine), &Value::Null, "{medicine}");
        }
        assert_eq!(v.badge("Carbamazepine")["label"], "HLA-B*15:02 positive");
        assert_eq!(v.grid["markers"], json!([{"marker": CARBAMAZEPINE, "present": true}]));
        assert_eq!(v.summary[0]["title"], "HLA-B*15:02 positive", "{}", v.summary);
        assert!(!v.text().contains("58:01"), "{}", v.text());
    }
    Ok(())
}

/// A negative, a marker that was not read and a typing that does not hold the marker are no positive.
#[tokio::test]
async fn what_is_not_positive_shows_no_positive() -> R {
    let mut unread = hla(OWN, true, "medium");
    unread["value"]["call_state"] = json!("no_call");
    let mut ambiguous = hla(OWN, true, "medium");
    ambiguous["value"]["alleles"] = json!(["HLA-B*07:02", "HLA-B*44:02"]);
    for (name, fact) in [
        ("negative", hla(OWN, false, "high")),
        ("negative pgx", pgx(OWN, false, "high")),
        ("unread", unread),
        ("ambiguous", ambiguous),
    ] {
        let v = views("alex", &[vec![fact]], false).await?;
        assert_eq!(v.badge("Allopurinol"), &Value::Null, "{name}");
        assert_eq!(v.summary, json!([]), "{name}");
        assert_eq!(v.home["chips"], json!([]), "{name}: {}", v.home);
        assert_eq!(v.grid["actionable"], json!(false), "{name}: {}", v.grid);
        assert!(!v.grid["markers"].to_string().contains("true"), "{name}: {}", v.grid);
    }
    Ok(())
}

/// A positive that the reader may not see leaves no trace: not in a view, and not in the audit entry. The file next
/// to it holds a normal marker that the reader may see.
#[tokio::test]
async fn a_hidden_positive_leaves_no_trace() -> R {
    let mut sensitive = hla(OWN, true, "high");
    sensitive["sensitivity"] = json!({"level": "sensitive"});
    let mut weak = hla(OWN, true, "high");
    weak["evidence"]["level"] = json!("E4");
    let mut by_default = hla(OWN, true, "high");
    by_default["hidden_by_default"] = json!(true);
    for (name, slug, fact) in [
        ("sensitive", "alex", sensitive.clone()),
        ("E4", "alex", weak),
        ("hidden by default", "alex", by_default),
        // the minor rule holds on the print too, whatever was ticked
        ("minor", "lucia", sensitive),
    ] {
        let files = [vec![fact], vec![hla(ABACAVIR, false, "high")]];
        let v = views(slug, &files, slug == "lucia").await?;
        let hidden = v.positive.clone().unwrap_or_default();
        assert!(!hidden.is_empty(), "{name}: the positive is stored");
        assert_eq!(
            v.grid["markers"],
            json!([{"marker": ABACAVIR, "present": false}]),
            "{name}"
        );
        assert_eq!(v.grid["actionable"], json!(false), "{name}");
        assert_eq!(v.badge("Allopurinol"), &Value::Null, "{name}");
        assert_eq!(v.home["chips"], json!([]), "{name}");
        assert_eq!(v.summary, json!([]), "{name}");
        assert!(
            !v.text().contains("58:01") && !v.text().contains(&hidden),
            "{name}: {}",
            v.text()
        );
        assert!(!v.audited.contains(&hidden), "{name}: {:?}", v.audited);
    }
    Ok(())
}

/// The owner ticked the sensitive findings for the print: the positive is one row, marked as sensitive.
#[tokio::test]
async fn a_ticked_sensitive_positive_is_one_marked_row() -> R {
    let mut fact = hla(OWN, true, "high");
    fact["sensitivity"] = json!({"level": "sensitive"});
    let v = views("alex", &[vec![fact]], true).await?;
    assert_eq!(v.summary.as_array().map(Vec::len), Some(1), "{}", v.summary);
    assert_eq!(v.summary[0]["title"], "HLA-B*58:01 positive");
    assert_eq!(v.summary[0]["sensitive"], true);
    assert!(v.summary[0]["note"].is_string(), "{}", v.summary);
    assert_eq!(v.badge("Allopurinol"), &Value::Null, "the home page has no tick");
    Ok(())
}
