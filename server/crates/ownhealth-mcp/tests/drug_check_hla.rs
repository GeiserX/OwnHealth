//! The agent tool gives the answer of the drug check page for the four drugs with an HLA marker. The page shows what
//! `ownhealth_rules::check_drug` returns. All data is made up.

mod common;

use common::*;
use ownhealth_core::access::all_scopes;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

fn hla(marker: &str, present: bool) -> Value {
    let gene = marker.split('*').next().unwrap_or_default();
    json!({
        "id": fact_id("hla", gene, marker),
        "category": "hla",
        "gene": gene,
        "value": {"alleles": [], "marker": marker, "present": present,
                  "call_state": if present { "alt" } else { "ref" }},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "medium", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

#[tokio::test]
async fn an_agent_gets_the_answer_of_the_drug_check_page() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    // HLA-A*31:01 is not in the files, and they disagree on HLA-B*58:01
    let first = [("HLA-B*15:02", true), ("HLA-B*57:01", false), ("HLA-B*58:01", true)];
    for (n, markers) in [&first[..], &[("HLA-B*58:01", false)][..]].iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HM-{n}"));
        doc["facts"] = markers.iter().map(|(m, present)| hla(m, *present)).collect();
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &w.rt.blobs, w.family.household_id, pid, &doc, &[], name, None).await?;
    }
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    for (drug, marker, disagree) in [
        ("abacavir", "HLA-B*57:01 negative", false),
        ("allopurinol", "HLA-B*58:01 positive", true),
        ("carbamazepine", "HLA-B*15:02 positive", false),
        ("phenytoin", "HLA-B*15:02 positive", false),
    ] {
        let mut c = w.conn().await?;
        let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
        drop(c);
        let env = agent
            .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
            .await?
            .ok();
        assert!(
            page["pgx"]
                .as_array()
                .is_some_and(|p| p.iter().any(|p| p["phenotype"] == marker)),
            "{page}"
        );
        assert!(page["guidance"].as_array().is_some_and(|g| !g.is_empty()), "{page}");
        assert_eq!(env["data"]["pgx"], page["pgx"], "{drug}");
        assert_eq!(env["data"]["guidance"], page["guidance"], "{drug}");
        for part in ["not_assessed", "limitations"] {
            let told = env[part].as_array().cloned().unwrap_or_default();
            for line in page[part].as_array().into_iter().flatten() {
                assert!(told.contains(line), "{drug} {part}: {line} is not in {told:?}");
            }
        }
        let says = env["limitations"].to_string().contains("disagree on HLA-B*58:01");
        assert_eq!(says, disagree, "{drug}: {}", env["limitations"]);
    }
    Ok(())
}

#[tokio::test]
async fn an_agent_and_the_page_agree_on_low_confidence_hla() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    let mut low_neg = hla("HLA-B*58:01", false);
    low_neg["confidence"]["level"] = json!("low");
    let mut low_pos = hla("HLA-B*57:01", true);
    low_pos["confidence"]["level"] = json!("low");
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("HM-LOW");
    doc["facts"] = json!([low_neg, low_pos]);
    synthetic::seed_genome(
        &mut c,
        &w.rt.blobs,
        w.family.household_id,
        pid,
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    for (drug, has_guidance) in [("allopurinol", false), ("abacavir", true)] {
        let mut c = w.conn().await?;
        let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
        drop(c);
        let env = agent
            .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
            .await?
            .ok();
        assert_eq!(
            page["guidance"].as_array().is_some_and(|g| !g.is_empty()),
            has_guidance,
            "{drug}: {page}"
        );
        assert_eq!(env["data"]["pgx"], page["pgx"], "{drug}");
        assert_eq!(env["data"]["guidance"], page["guidance"], "{drug}");
        for part in ["not_assessed", "limitations"] {
            let told = env[part].as_array().cloned().unwrap_or_default();
            for line in page[part].as_array().into_iter().flatten() {
                assert!(told.contains(line), "{drug} {part}: {line} is not in {told:?}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_full_findings_never_copy_unread_or_withheld_guidance() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let visible = hla("HLA-B*58:01", true);
    let mut unread = hla("HLA-B*58:01", false);
    unread["confidence"]["level"] = json!("low");
    unread["value"]["call_state"] = json!("no_call");
    unread["drug_guidance"] =
        json!([{"drug":"allopurinol","level":"A","source":"DPWG","recommendation":"Excluded text"}]);
    let mut hidden = unread.clone();
    hidden["sensitivity"]["level"] = json!("sensitive");
    for (slug, files) in [
        ("alex", [&visible, &hidden, &unread]),
        ("sam", [&unread, &hidden, &visible]),
    ] {
        for (n, fact) in files.into_iter().enumerate() {
            let mut doc = synthetic::sam_facts();
            doc["subject"]["sample_id"] = json!(format!("FULL-{slug}-{n}"));
            doc["facts"] = json!([fact]);
            synthetic::seed_genome(
                &mut c,
                &w.rt.blobs,
                w.family.household_id,
                w.pid(slug),
                &doc,
                &[],
                "genome-facts.json",
                None,
            )
            .await?;
        }
    }
    drop(c);
    for slug in ["alex", "sam"] {
        let token = w
            .token(Tok {
                user: slug,
                profiles: vec![slug],
                ..Tok::default()
            })
            .await?;
        let client = w.connect_real(&token).await?;
        let env = client
            .call_tool(
                "get_genome_findings",
                json!({"profile":slug,"gene":"HLA-B","detail":"full"}),
            )
            .await?
            .ok();
        assert_eq!(env["data"]["findings"][0]["drug_guidance"], json!([]), "{env}");
        assert!(!env.to_string().contains("Excluded text"));
        let drug = client
            .call_tool("check_drug", json!({"profile":slug,"drug":"allopurinol"}))
            .await?
            .ok();
        assert_eq!(drug["data"]["guidance"][0]["recommendation_id"], 8608486, "{drug}");
        assert!(!drug.to_string().contains("Excluded text"));
    }
    Ok(())
}

/// One result of a gene, as a file gives it.
fn pgx(gene: &str, diplotype: &str, phenotype: &str, score: Option<f64>, confidence: &str) -> Value {
    let mut fact = json!({
        "id": fact_id("pgx", gene, gene),
        "category": "pgx",
        "gene": gene,
        "value": {"diplotype": diplotype, "phenotype": phenotype, "call_state": "alt"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": confidence, "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    });
    if let Some(score) = score {
        fact["value"]["activity_score"] = json!(score);
    }
    fact
}

/// The results differ and so do the CPIC texts.
#[tokio::test]
async fn an_agent_and_the_page_agree_when_pgx_files_disagree() -> R {
    // one result that changes the dose, and one that leads to the usual-dose text for one population
    for (diplotype, phenotype) in [("*2/*2", "Poor Metabolizer"), ("*1/*17", "Rapid Metabolizer")] {
        let normal = pgx("CYP2C19", "*1/*1", "Normal Metabolizer", None, "high");
        let other = pgx("CYP2C19", diplotype, phenotype, None, "medium");
        for files in [[&normal, &other], [&other, &normal]] {
            page_and_agent_agree("clopidogrel", files, "the CPIC text is not the same for every result").await?;
        }
    }
    Ok(())
}

/// The results differ, but the CPIC text is the same.
#[tokio::test]
async fn an_agent_and_the_page_agree_when_two_results_lead_to_one_text() -> R {
    let two = pgx("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high");
    let less = pgx("CYP2D6", "*1/*9", "Normal Metabolizer", Some(1.5), "medium");
    for files in [[&two, &less], [&less, &two]] {
        page_and_agent_agree("codeine", files, "lead to the same CPIC text").await?;
    }
    Ok(())
}

/// Both answers show the two results with their sources, name the disagreement and say `note`.
async fn page_and_agent_agree(drug: &str, files: [&Value; 2], note: &str) -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    for (n, fact) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HM-PGX-{n}"));
        doc["facts"] = json!([*fact]);
        synthetic::seed_genome(
            &mut c,
            &w.rt.blobs,
            w.family.household_id,
            pid,
            &doc,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
    }
    drop(c);
    let agent = w.connect_real(&w.tok().await?).await?;
    let mut c = w.conn().await?;
    let page = ownhealth_rules::check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
    drop(c);
    let env = agent
        .call_tool("check_drug", json!({"profile": "alex", "drug": drug}))
        .await?
        .ok();
    assert_eq!(page["pgx"].as_array().map(Vec::len), Some(2), "{page}");
    assert_ne!(page["pgx"][0]["src"], page["pgx"][1]["src"], "{page}");
    assert_eq!(env["data"]["pgx"], page["pgx"]);
    assert_eq!(env["data"]["guidance"], page["guidance"]);
    for part in ["not_assessed", "limitations"] {
        let told = env[part].as_array().cloned().unwrap_or_default();
        for line in page[part].as_array().into_iter().flatten() {
            assert!(told.contains(line), "{part}: {line} is not in {told:?}");
        }
    }
    let gene = files[0]["gene"].as_str().unwrap_or_default();
    for text in [format!("disagree on {gene}").as_str(), note] {
        assert!(env["limitations"].to_string().contains(text), "{text}: {env}");
    }
    Ok(())
}

/// The CYP2C9 result of the tests below. No CPIC row for phenytoin has its score, so the check names the gene and its
/// phenotype in a sentence that cites no source.
fn odd_cyp2c9() -> Value {
    pgx("CYP2C9", "*1/*3", "Intermediate Metabolizer", Some(0.7), "high")
}

/// Alex with a positive HLA-B*15:02 since 1 June 2026, and a second file from `imported` that holds [`odd_cyp2c9`] or,
/// for the twin who never had that result, does not.
async fn phenytoin_world(imported: &str, with_result: bool) -> anyhow::Result<World> {
    let w = world().await?;
    let mut c = w.conn().await?;
    let mut second = vec![pgx("TPMT", "*1/*1", "Normal Metabolizer", None, "high")];
    if with_result {
        second.push(odd_cyp2c9());
    }
    for (sample, facts, at) in [
        ("HM-DAY-0", vec![hla("HLA-B*15:02", true)], "2026-06-01T08:00:00Z"),
        ("HM-DAY-1", second, imported),
    ] {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(sample);
        doc["facts"] = json!(facts);
        let (blobs, home, pid) = (&w.rt.blobs, w.family.household_id, w.pid("alex"));
        synthetic::seed_genome(
            &mut c,
            blobs,
            home,
            pid,
            &doc,
            &[],
            "genome-facts.json",
            Some(at.parse()?),
        )
        .await?;
    }
    drop(c);
    Ok(w)
}

/// The whole answer for phenytoin as of `at` (None: now), without its own clock.
async fn phenytoin_as_of(w: &World, at: Option<&str>) -> anyhow::Result<Value> {
    let agent = w.connect_real(&w.tok().await?).await?;
    let mut args = json!({"profile": "alex", "drug": "phenytoin"});
    if let Some(at) = at {
        args["as_of"] = json!(at);
    }
    let mut env = agent.call_tool("check_drug", args).await?.ok();
    assert!(
        env["data"]["guidance"].as_array().is_some_and(|g| !g.is_empty()),
        "{at:?}: the HLA-B warning stays: {env}"
    );
    assert!(env["generated_at"].is_string(), "{env}");
    env["generated_at"] = Value::Null;
    Ok(env)
}

/// The answer with each source named by the place where it first shows, so the answers for two people compare.
fn without_source_ids(mut env: Value) -> Value {
    fn walk(v: &mut Value, seen: &mut Vec<String>) {
        match v {
            Value::String(s) if s.starts_with("src_") => {
                let n = seen.iter().position(|x| x == s).unwrap_or_else(|| {
                    seen.push(s.clone());
                    seen.len() - 1
                });
                *s = format!("source {n}");
            }
            Value::Array(items) => items.iter_mut().for_each(|x| walk(x, seen)),
            Value::Object(m) => m.values_mut().for_each(|x| walk(x, seen)),
            _ => {}
        }
    }
    walk(&mut env, &mut Vec::new());
    env
}

/// The source of the CYP2C9 result.
async fn cyp2c9_source(w: &World) -> anyhow::Result<String> {
    let mut c = w.conn().await?;
    let sql = "select src_id from genome_finding where profile_id = $1 and fact_id = $2";
    Ok(sqlx::query_scalar(sql)
        .bind(w.pid("alex"))
        .bind(odd_cyp2c9()["id"].as_str())
        .fetch_one(&mut *c)
        .await?)
}

/// Withdraw the CYP2C9 result from one instant to another, or for good.
async fn withdrawn(w: &World, from: &str, to: Option<&str>) -> R {
    let mut c = w.conn().await?;
    sqlx::query(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at, restored_at) \
         values ($1, $2, 'Synthetic', cast($3 as text)::timestamptz, cast($4 as text)::timestamptz)",
    )
    .bind(w.pid("alex"))
    .bind(odd_cyp2c9()["id"].as_str())
    .bind(from)
    .bind(to)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The sentence, the row and the source of the CYP2C9 result are all in the answer, or none is and the whole answer is
/// the one of the twin.
async fn all_or_nothing(w: &World, twin: &World, at: Option<&str>, on_file: bool) -> R {
    let src = cyp2c9_source(w).await?;
    let env = phenytoin_as_of(w, at).await?;
    let sentence = env["not_assessed"]
        .to_string()
        .contains("CYP2C9: no CPIC recommendation text in the snapshot matches Intermediate Metabolizer");
    let row = env["data"]["pgx"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|r| r["gene"] == "CYP2C9"));
    let source = env["data"].to_string().contains(&src);
    assert_eq!(
        (sentence, row, source),
        (on_file, on_file, on_file),
        "{at:?}: sentence, row and source: {env}"
    );
    // the twin answers for the same day, also when midnight falls between the two calls
    let without = without_source_ids(phenytoin_as_of(twin, at.or(env["as_of"].as_str())).await?);
    let says = without["not_assessed"].to_string();
    assert!(
        says.contains("CYP2C9: no genome finding on record"),
        "{at:?}, the twin: {says}"
    );
    let env = without_source_ids(env);
    assert_eq!(env == without, !on_file, "{at:?}, the whole answer:\n{env}\n{without}");
    Ok(())
}

const SAME_DAY: &str = "2026-06-01T08:00:00Z";

/// The drug check reads whole days, and the source rule judges a withdrawal at the same instant, the end of that day.
/// Judged at 12:00, a result withdrawn at 10:00 and restored at 14:00 lost its row and its source, while the list of
/// parts that were not assessed, which cites no source, still told its phenotype (#623).
#[tokio::test]
async fn a_result_restored_the_same_day_is_whole_in_the_drug_check() -> R {
    let w = phenytoin_world(SAME_DAY, true).await?;
    let twin = phenytoin_world(SAME_DAY, false).await?;
    withdrawn(&w, "2026-06-10T10:00:00Z", Some("2026-06-10T14:00:00Z")).await?;
    for at in [
        "2026-06-09",
        "2026-06-10",
        "2026-06-10T09:00:00Z",
        "2026-06-10T12:00:00Z",
        // the same instant, written with an offset
        "2026-06-10T07:00:00-05:00",
        "2026-06-10T15:00:00Z",
    ] {
        all_or_nothing(&w, &twin, Some(at), true).await?;
    }
    Ok(())
}

/// A result that is still withdrawn at the end of the day is in no part of the answer, whatever time the agent names.
#[tokio::test]
async fn a_result_withdrawn_for_good_leaves_the_answer_of_a_person_without_it() -> R {
    let w = phenytoin_world(SAME_DAY, true).await?;
    let twin = phenytoin_world(SAME_DAY, false).await?;
    withdrawn(&w, "2026-06-10T10:00:00Z", None).await?;
    all_or_nothing(&w, &twin, Some("2026-06-09T12:00:00Z"), true).await?;
    // 03:00 of 10 June in UTC: the day the agent wrote counts, and the result is on file at its end
    all_or_nothing(&w, &twin, Some("2026-06-09T22:00:00-05:00"), true).await?;
    for at in [
        Some("2026-06-10"),
        Some("2026-06-10T09:00:00Z"),
        Some("2026-06-10T12:00:00Z"),
        Some("2026-06-11T12:00:00Z"),
        None,
    ] {
        all_or_nothing(&w, &twin, at, false).await?;
    }
    Ok(())
}

/// The end of today is still to come: a withdrawal made now counts at once, and so does a restore.
#[tokio::test]
async fn a_withdrawal_of_today_counts_at_once() -> R {
    let w = phenytoin_world(SAME_DAY, true).await?;
    let twin = phenytoin_world(SAME_DAY, false).await?;
    let (alex, id) = (
        w.pid("alex"),
        odd_cyp2c9()["id"].as_str().unwrap_or_default().to_string(),
    );
    all_or_nothing(&w, &twin, None, true).await?;
    let mut c = w.conn().await?;
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &id, "Synthetic", None).await?;
    // the database's own day after each write, which is the clock that stamped it
    let today = "select (clock_timestamp() at time zone 'utc')::date::text";
    let day: String = sqlx::query_scalar(today).fetch_one(&mut *c).await?;
    for at in [None, Some(day.as_str())] {
        all_or_nothing(&w, &twin, at, false).await?;
    }
    let open: uuid::Uuid =
        sqlx::query_scalar("select id from genome_finding_withdrawal where profile_id = $1 and restored_at is null")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &id, open, None).await?;
    let day: String = sqlx::query_scalar(today).fetch_one(&mut *c).await?;
    for at in [None, Some(day.as_str())] {
        all_or_nothing(&w, &twin, at, true).await?;
    }
    Ok(())
}

/// A file imported at 14:00 counts for the whole day, and the answer for 12:00 says that later data can be included.
#[tokio::test]
async fn a_file_imported_later_that_day_is_whole_in_the_drug_check() -> R {
    let w = phenytoin_world("2026-06-10T14:00:00Z", true).await?;
    let twin = phenytoin_world("2026-06-10T14:00:00Z", false).await?;
    all_or_nothing(&w, &twin, Some("2026-06-09"), false).await?;
    all_or_nothing(&w, &twin, Some("2026-06-10"), true).await?;
    all_or_nothing(&w, &twin, Some("2026-06-10T12:00:00Z"), true).await?;
    let env = phenytoin_as_of(&w, Some("2026-06-10T12:00:00Z")).await?;
    let says = env["limitations"].to_string();
    assert!(says.contains("data recorded later that day can be included"), "{says}");
    Ok(())
}
