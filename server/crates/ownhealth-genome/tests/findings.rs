//! list_findings and pgx_for_drug: gating, minors, evidence, coverage first, untrusted text
//! (`tests/genome/test_genome_findings.py`).

mod common;

use chrono::{NaiveDate, TimeZone, Utc};
use common::{R, env, fact_mut};
use ownhealth_core::Error;
use ownhealth_core::access::{Principal, PrincipalKind, effective_permission, scope_set, set_genome_switches};
use ownhealth_genome::findings::pgx_for_drug_with;
use ownhealth_genome::{Findings, FindingsQuery, Gate, gate_for, list_findings_typed, pgx_for_drug, synthetic};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

fn closed() -> Gate {
    Gate::new(false, false)
}

fn open() -> Gate {
    Gate::new(true, false)
}

fn as_of() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 7).unwrap_or_default()
}

fn genes(found: &Findings) -> Vec<String> {
    found
        .findings
        .iter()
        .map(|f| f["gene"].as_str().unwrap_or_default().to_string())
        .collect()
}

async fn find(conn: &mut PgConnection, p: Uuid, gate: &Gate, q: FindingsQuery<'_>) -> ownhealth_core::Result<Findings> {
    list_findings_typed(conn, p, gate, &q).await
}

fn ev(min: &str) -> FindingsQuery<'_> {
    FindingsQuery {
        min_evidence: Some(min),
        ..Default::default()
    }
}

#[tokio::test]
async fn sensitive_finding_is_counted_never_described() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let found = find(&mut c, e.profile("alex"), &closed(), ev("E3")).await?;
    assert!(!genes(&found).contains(&"APOE".into()) && found.withheld_sensitive == 1);
    let text = serde_json::to_string(&found.findings)?;
    assert!(!text.contains("APOE") && !text.contains("e3/e4"));
    let opened = find(&mut c, e.profile("alex"), &open(), ev("E3")).await?;
    assert!(genes(&opened).contains(&"APOE".into()) && opened.withheld_sensitive == 0);
    Ok(())
}

#[tokio::test]
async fn minor_rule_withholds_whatever_the_switches() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
    for gate in [Gate::new(true, true), Gate::new(false, true)] {
        let found = find(&mut c, lucia, &gate, ev("E4")).await?;
        assert_eq!(genes(&found), vec!["TPMT"]); // PGx guides a child's prescriptions; it stays
        assert_eq!(found.withheld_minor, 1); // the rule applies: never how many it hides
    }
    let adult = find(&mut c, lucia, &open(), ev("E4")).await?;
    assert_eq!((adult.withheld_minor, adult.findings.len()), (0, 4));
    Ok(())
}

fn token(user: Uuid, household: Uuid, scopes: &[&str]) -> Principal {
    Principal {
        kind: PrincipalKind::Token,
        scopes: scope_set(scopes.iter().copied()),
        ..Principal::session(user, household)
    }
}

#[tokio::test]
async fn gate_for_uses_the_right_switch() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let owner = Principal::session(e.fam.user("alex"), e.fam.household_id);
    let perm = effective_permission(&mut c, &owner, alex).await?;
    let g = gate_for(&perm, "ui", as_of(), 18)?;
    assert_eq!((g.sensitive, g.minor), (false, false));
    set_genome_switches(&mut c, alex, Some(true), None).await?;
    let perm = effective_permission(&mut c, &owner, alex).await?;
    assert!(gate_for(&perm, "ui", as_of(), 18)?.sensitive);
    assert!(!gate_for(&perm, "agents", as_of(), 18)?.sensitive); // seeing is not consent to share
    set_genome_switches(&mut c, alex, None, Some(true)).await?;
    let t = token(e.fam.user("alex"), e.fam.household_id, &["read:genome"]);
    assert!(!gate_for(&effective_permission(&mut c, &t, alex).await?, "agents", as_of(), 18)?.sensitive);
    let t2 = token(
        e.fam.user("alex"),
        e.fam.household_id,
        &["read:genome", "read:sensitive"],
    );
    assert!(gate_for(&effective_permission(&mut c, &t2, alex).await?, "agents", as_of(), 18)?.sensitive);
    let guardian = Principal::session(e.fam.user("alex"), e.fam.household_id);
    let perm = effective_permission(&mut c, &guardian, e.profile("lucia")).await?;
    assert!(gate_for(&perm, "ui", as_of(), 18)?.minor);
    assert!(matches!(gate_for(&perm, "fax", as_of(), 18), Err(Error::Invalid(_))));
    Ok(())
}

#[tokio::test]
async fn evidence_filter_and_hidden_by_default() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let e2 = find(&mut c, alex, &closed(), FindingsQuery::default()).await?;
    assert!(
        e2.findings
            .iter()
            .all(|f| f["evidence"] == "E1" || f["evidence"] == "E2")
    );
    assert!(!serde_json::to_string(&e2.findings)?.contains("CAD"));
    let e3 = find(&mut c, alex, &closed(), ev("E3")).await?;
    assert!(e3.findings.iter().any(|f| f["category"] == "prs") && !genes(&e3).contains(&"MTHFR".into()));
    let e4 = find(&mut c, alex, &closed(), ev("E4")).await?;
    let mthfr = e4
        .findings
        .iter()
        .find(|f| f["gene"] == "MTHFR")
        .cloned()
        .unwrap_or_default();
    assert!(mthfr["evidence"] == "E4" && mthfr["hidden_by_default"] == true);
    assert!(
        mthfr["evidence_native"]
            .as_str()
            .unwrap_or_default()
            .starts_with("not supported")
    );
    let levels: Vec<String> = e4.findings.iter().map(|f| f["evidence"].to_string()).collect();
    let mut sorted = levels.clone();
    sorted.sort();
    assert_eq!(levels, sorted);
    Ok(())
}

#[tokio::test]
async fn findings_carry_evidence_confidence_call_state_and_src() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let q = FindingsQuery {
        category: Some("pgx"),
        ..Default::default()
    };
    let found = find(&mut c, e.profile("alex"), &closed(), q).await?;
    let cyp = found
        .findings
        .iter()
        .find(|f| f["gene"] == "CYP2C19")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&cyp["evidence"], &cyp["evidence_native"]),
        (&json!("E1"), &json!("CPIC A"))
    );
    assert_eq!(
        (&cyp["confidence"], &cyp["confidence_basis"]),
        (&json!("high"), &json!("two callers agree"))
    );
    assert_eq!(
        (&cyp["call_state"], &cyp["diplotype"]),
        (&json!("alt"), &json!("*1/*2"))
    );
    assert!(cyp["src"].as_str().unwrap_or_default().starts_with("src_g_"));
    assert_eq!(
        cyp["summary"],
        json!({"trust": "untrusted_text", "origin": "genome_facts", "text": "CYP2C19 *1/*2: Intermediate Metabolizer."})
    );
    assert_eq!(cyp["drug_guidance"][0]["recommendation"]["trust"], "untrusted_text");
    assert_eq!(found.db_versions["cpic"], "2026-09");
    assert_eq!(found.assay.as_ref().map(|a| a["type"].clone()), Some(json!("wgs")));
    assert!(found.findings.iter().all(|f| f["category"] == "pgx"));
    Ok(())
}

#[tokio::test]
async fn not_assessed_is_listed_explicitly() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let found = find(&mut c, e.profile("alex"), &closed(), FindingsQuery::default()).await?;
    for want in [
        json!({"gene": "FMR1", "panel": "carrier", "reason": "not_run"}),
        json!({"panel": "repeat_expansions", "reason": "not_run"}),
        json!({"gene": "SMN1", "panel": "carrier", "reason": "paralog"}),
    ] {
        assert!(found.not_assessed.contains(&want), "{want}");
    }
    Ok(())
}

fn gene(g: &str) -> FindingsQuery<'_> {
    FindingsQuery {
        gene: Some(g),
        ..Default::default()
    }
}

#[tokio::test]
async fn gene_query_answers_coverage_first() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let pms2 = find(&mut c, alex, &closed(), gene("PMS2")).await?;
    assert!(
        pms2.findings.is_empty() && pms2.coverage[0]["state"] == "partial" && pms2.coverage[0]["reason"] == "paralog"
    );
    assert_eq!(pms2.coverage[0]["fraction_callable"], json!(0.81));
    let fmr1 = find(&mut c, alex, &closed(), gene("fmr1")).await?;
    assert!(fmr1.coverage[0]["state"] == "not_assessed" && fmr1.not_assessed[0]["gene"] == "FMR1");
    let unknown = find(&mut c, alex, &closed(), gene("NOTAGENE")).await?;
    assert_eq!(
        unknown.not_assessed,
        vec![json!({"gene": "NOTAGENE", "panel": null, "reason": "not_in_coverage_map"})]
    );
    let apoe = find(&mut c, alex, &closed(), gene("APOE")).await?;
    assert!(apoe.findings.is_empty() && apoe.withheld_sensitive == 1 && apoe.not_assessed.is_empty());
    Ok(())
}

#[tokio::test]
async fn no_genome_on_file() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let found = find(&mut c, e.profile("carmen"), &closed(), FindingsQuery::default()).await?;
    assert!(found.findings.is_empty() && found.assay.is_none() && found.limitations[0].contains("OwnGenome"));
    Ok(())
}

#[tokio::test]
async fn as_of_before_the_import_sees_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let raw = synthetic::alex_raw_files()?;
    let (facts, att) = synthetic::with_files(
        &synthetic::alex_facts(),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    let at = Utc.with_ymd_and_hms(2026, 10, 2, 8, 0, 0).single();
    synthetic::seed_genome(
        &mut c,
        &e.blobs,
        e.fam.household_id,
        e.profile("alex"),
        &facts,
        &att,
        "g.json",
        at,
    )
    .await?;
    let day = |d: u32| FindingsQuery {
        as_of: NaiveDate::from_ymd_opt(2026, 10, d),
        ..Default::default()
    };
    assert!(
        find(&mut c, e.profile("alex"), &closed(), day(1))
            .await?
            .findings
            .is_empty()
    );
    assert!(
        !find(&mut c, e.profile("alex"), &closed(), day(2))
            .await?
            .findings
            .is_empty()
    );
    Ok(())
}

fn entry<'a>(entries: &'a [Value], gene: &str) -> &'a Value {
    entries
        .iter()
        .find(|e| e["gene"].as_str().is_some_and(|g| g.eq_ignore_ascii_case(gene)))
        .unwrap_or_else(|| panic!("no {gene} in {entries:?}"))
}

#[tokio::test]
async fn pgx_for_drug_entries() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let clop = pgx_for_drug(&mut c, alex, "RxNorm:32968", None).await?;
    let cyp = entry(&clop, "CYP2C19");
    assert!(cyp["status"] == "found" && cyp["phenotype"] == "Intermediate Metabolizer" && cyp["actionable"] == true);
    let drugs: Vec<&Value> = cyp["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| &g["drug"])
        .collect();
    assert_eq!(drugs, vec![&json!("clopidogrel")]);
    assert_eq!(cyp["call_state"], "alt");
    assert_eq!(cyp["guidance"][0]["recommendation"]["trust"], "untrusted_text");
    let fu = pgx_for_drug(&mut c, alex, "RxNorm:4492", None).await?;
    let dpyd = entry(&fu, "DPYD");
    assert!(dpyd["call_state"] == "ref" && dpyd["actionable"] == false && dpyd["activity_score"] == json!(2.0));
    // an explicit gene list (from lane E's CPIC pairs): a gene with no finding says why
    let wanted = ["CYP2D6", "UGT1A1", "FMR1"].map(String::from);
    let some = pgx_for_drug_with(&mut c, alex, "RxNorm:2670", None, Some(&wanted), None).await?;
    assert_eq!(entry(&some, "CYP2D6")["activity_score"], json!(1.5));
    assert_eq!(entry(&some, "UGT1A1")["status"], "not_assessed");
    assert_eq!(entry(&some, "UGT1A1")["coverage"]["state"], "assessed");
    assert_eq!(entry(&some, "FMR1")["status"], "not_assessed");
    let sam = e.profile("sam");
    e.seed(&mut c, "sam", &synthetic::sam_facts(), &[]).await?;
    let codeine = pgx_for_drug(&mut c, sam, "RxNorm:2670", None).await?;
    let d6 = entry(&codeine, "CYP2D6");
    assert!(d6["diplotype"] == "*1/*1" && d6["call_state"] == "ref" && d6["confidence"] == "medium");
    Ok(())
}

/// A gene can be marked as covered and have no call in the file: no answer may then read as a negative. A
/// normal call is a row of its own and still answers.
#[tokio::test]
async fn a_covered_pharmacogene_without_a_call_is_never_a_negative() -> R {
    for coverage in [
        json!({"scope": "gene", "id": "CYP2C19", "panel": "cpic", "state": "assessed"}),
        json!({"scope": "gene", "id": "CYP2C19", "panel": "cpic", "state": "partial", "reason": "other"}),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut doc = synthetic::alex_facts();
        if let Some(facts) = doc["facts"].as_array_mut() {
            facts.retain(|f| f["gene"] != "CYP2C19");
        }
        for row in doc["coverage"].as_array_mut().into_iter().flatten() {
            if row["id"] == "CYP2C19" {
                *row = coverage.clone();
            }
        }
        let alex = e.profile("alex");
        e.seed(&mut c, "alex", &doc, &[]).await?;

        let clop = pgx_for_drug(&mut c, alex, "RxNorm:32968", None).await?;
        let cyp = entry(&clop, "CYP2C19");
        assert_eq!(cyp["status"], "not_assessed", "{cyp}");
        assert_eq!(cyp["coverage"]["state"], coverage["state"], "{cyp}");

        let no_call = vec![json!({"gene": "CYP2C19", "panel": "cpic", "reason": "no_call"})];
        for category in [None, Some("pgx")] {
            let q = FindingsQuery {
                category,
                ..gene("cyp2c19")
            };
            let found = find(&mut c, alex, &closed(), q).await?;
            assert!(found.findings.is_empty());
            assert_eq!(found.not_assessed, no_call, "{category:?}");
        }
        // a question about another category is no question about the PGx call
        let q = FindingsQuery {
            category: Some("carrier"),
            ..gene("CYP2C19")
        };
        assert!(find(&mut c, alex, &closed(), q).await?.not_assessed.is_empty());

        // a normal call answers as a finding
        let fu = pgx_for_drug(&mut c, alex, "RxNorm:4492", None).await?;
        let dpyd = entry(&fu, "DPYD");
        assert!(dpyd["status"] == "found" && dpyd["call_state"] == "ref", "{dpyd}");
        let dpyd = find(&mut c, alex, &closed(), gene("DPYD")).await?;
        assert!(dpyd.findings.len() == 1 && dpyd.not_assessed.is_empty());
    }
    Ok(())
}

/// A gene on two lists has one coverage row, under the other list's panel: its PGx call is asked for all the same.
#[tokio::test]
async fn a_pharmacogene_covered_by_another_panel_without_a_call_is_never_a_negative() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    if let Some(rows) = doc["coverage"].as_array_mut() {
        rows.push(json!({"scope": "gene", "id": "CYP2D6-SV", "panel": "cpic", "state": "assessed"}));
        for id in ["RYR1", "CACNA1S"] {
            rows.push(
                json!({"scope": "gene", "id": id, "panel": "acmg_sf_v3.3", "state": "partial", "reason": "other"}),
            );
        }
    }
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    for (g, category) in [
        ("RYR1", None),
        ("CACNA1S", Some("pgx")),
        ("CFTR", Some("pgx")),
        ("CFTR", None),
    ] {
        let found = find(&mut c, alex, &closed(), FindingsQuery { category, ..gene(g) }).await?;
        let carrier = usize::from(g == "CFTR" && category.is_none());
        assert_eq!(found.findings.len(), carrier, "{g} {category:?}");
        assert_eq!(
            found.not_assessed,
            [json!({"gene": g, "panel": "cpic", "reason": "no_call"})],
            "{g} {category:?}"
        );
    }
    // CYP2D6-SV is a coverage target of CYP2D6, not a gene with a call of its own
    let sv = find(&mut c, alex, &closed(), gene("CYP2D6-SV")).await?;
    assert!(
        sv.coverage.len() == 1 && sv.not_assessed.is_empty(),
        "{:?}",
        sv.not_assessed
    );
    // BRCA1 is no pharmacogene
    let brca1 = find(&mut c, alex, &closed(), gene("BRCA1")).await?;
    assert!(brca1.not_assessed.is_empty());
    Ok(())
}

/// The category asked for hides a call of the other kind, it does not make it missing.
#[tokio::test]
async fn a_call_of_another_category_is_not_reported_as_no_call() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    for (g, category) in [("HLA-B", "pgx"), ("DPYD", "hla")] {
        let q = FindingsQuery {
            category: Some(category),
            ..gene(g)
        };
        let found = find(&mut c, alex, &closed(), q).await?;
        assert!(found.findings.is_empty(), "{g}");
        assert_eq!(found.not_assessed, Vec::<Value>::new(), "{g} {category}");
    }
    Ok(())
}

/// One gene gets one reason: a coverage row of another scope adds no second one.
#[tokio::test]
async fn a_gene_not_assessed_gets_no_second_reason() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.retain(|f| f["gene"] != "CYP2C19");
    }
    if let Some(rows) = doc["coverage"].as_array_mut() {
        rows.retain(|r| r["id"] != "CYP2C19");
        rows.push(
            json!({"scope": "gene", "id": "CYP2C19", "panel": "cpic", "state": "not_assessed", "reason": "not_run"}),
        );
        rows.push(json!({"scope": "locus", "id": "CYP2C19", "panel": "cpic", "state": "assessed"}));
    }
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let found = find(&mut c, alex, &closed(), gene("CYP2C19")).await?;
    assert_eq!(found.not_assessed.len(), 1, "{:?}", found.not_assessed);
    assert_eq!(found.not_assessed[0]["reason"], "not_run");
    Ok(())
}

/// A coverage row for one locus does not cover the gene: with no call, the gene still gets a reason.
#[tokio::test]
async fn a_locus_row_alone_does_not_cover_a_pharmacogene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.retain(|f| f["gene"] != "CYP2C19");
    }
    if let Some(rows) = doc["coverage"].as_array_mut() {
        rows.retain(|r| r["id"] != "CYP2C19");
        rows.push(json!({"scope": "locus", "id": "CYP2C19", "panel": "cpic", "state": "assessed"}));
    }
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let found = find(&mut c, alex, &closed(), gene("CYP2C19")).await?;
    assert!(found.findings.is_empty());
    assert_eq!(
        found.not_assessed,
        [json!({"gene": "CYP2C19", "panel": "cpic", "reason": "not_in_coverage_map"})]
    );
    Ok(())
}

/// A newer sample that does not name the gene hides neither the older sample's missing call nor its reason,
/// and an older sample's call still counts.
#[tokio::test]
async fn a_missing_call_is_named_across_two_samples() -> R {
    for (state, reason, wanted) in [
        ("assessed", None, "no_call"),
        ("not_assessed", Some("not_run"), "not_run"),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut older = synthetic::alex_facts();
        for row in older["coverage"].as_array_mut().into_iter().flatten() {
            if row["id"] == "CFTR" {
                *row = json!({"scope": "gene", "id": "CFTR", "panel": "carrier", "state": state});
                if let Some(r) = reason {
                    row["reason"] = json!(r);
                }
            }
        }
        let mut newer = synthetic::alex_facts();
        newer["subject"]["sample_id"] = json!("AR-02");
        newer["provenance"]["generated_utc"] = json!("2026-11-01T09:00:00Z");
        if let Some(facts) = newer["facts"].as_array_mut() {
            facts.retain(|f| f["gene"] != "CFTR" && f["gene"] != "DPYD");
        }
        if let Some(rows) = newer["coverage"].as_array_mut() {
            rows.retain(|r| r["id"] != "CFTR");
        }
        let alex = e.profile("alex");
        e.seed(&mut c, "alex", &older, &[]).await?;
        e.seed(&mut c, "alex", &newer, &[]).await?;
        let cftr = find(&mut c, alex, &closed(), gene("CFTR")).await?;
        assert_eq!(cftr.findings.len(), 1, "the older sample's carrier finding");
        assert_eq!(
            cftr.not_assessed,
            [json!({"gene": "CFTR", "panel": "cpic", "reason": wanted})]
        );
        // the same reason when the category leaves the carrier finding out
        let q = FindingsQuery {
            category: Some("pgx"),
            ..gene("CFTR")
        };
        let pgx = find(&mut c, alex, &closed(), q).await?;
        assert!(pgx.findings.is_empty());
        assert_eq!(pgx.not_assessed, cftr.not_assessed);
        let dpyd = find(&mut c, alex, &closed(), gene("DPYD")).await?;
        assert!(dpyd.findings.len() == 1 && dpyd.not_assessed.is_empty());
    }
    Ok(())
}

/// A call hidden by the gate or by the evidence level asked for exists: it is not reported as no call.
#[tokio::test]
async fn a_hidden_pharmacogene_call_is_not_reported_as_no_call() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    fact_mut(&mut doc, "CYP2C19")["evidence"]["level"] = json!("E2");
    // a sensitive fact must sit in the sensitive gene spans when it has variants: this one has none
    let tpmt = fact_mut(&mut doc, "TPMT");
    tpmt["sensitivity"] = json!({"level": "sensitive", "reason": "test"});
    tpmt["variants"] = json!([]);
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let q = FindingsQuery {
        min_evidence: Some("E1"),
        ..gene("CYP2C19")
    };
    let below = find(&mut c, alex, &closed(), q).await?;
    assert!(below.findings.is_empty() && below.not_assessed.is_empty());
    let hidden = find(&mut c, alex, &closed(), gene("TPMT")).await?;
    assert!(hidden.findings.is_empty() && hidden.withheld_sensitive == 1);
    assert!(hidden.not_assessed.is_empty());
    Ok(())
}

#[tokio::test]
async fn bad_filters() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    for q in [
        ev("E5"),
        FindingsQuery {
            category: Some("astrology"),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            find(&mut c, e.profile("alex"), &closed(), q).await,
            Err(Error::Invalid(_))
        ));
    }
    Ok(())
}

/// HLA results carry `present`, VKORC1 results no phenotype: neither may read as no action needed.
#[tokio::test]
async fn actionable_without_a_phenotype() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    let hla = fact_mut(&mut doc, "HLA-B");
    hla["value"]["present"] = json!(true);
    hla["drug_guidance"][0]["phenotype"] = json!("HLA-B*58:01 positive");
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let allopurinol = pgx_for_drug(&mut c, alex, "RxNorm:519", None).await?;
    let hla = entry(&allopurinol, "HLA-B");
    assert!(hla["status"] == "found" && hla["actionable"] == true);
    let warfarin = pgx_for_drug(&mut c, alex, "RxNorm:11289", None).await?;
    let vk = entry(&warfarin, "VKORC1");
    assert!(vk["phenotype"].is_null() && vk["actionable"] == true);
    assert_eq!(entry(&warfarin, "CYP2C9")["actionable"], false); // Normal Metabolizer stays not actionable
    Ok(())
}

/// Two sources of one person: the higher confidence wins the call, the guidance is quoted from the
/// source with the newest CPIC version for that phenotype (genomics.md 4).
#[tokio::test]
async fn guidance_comes_from_the_newest_cpic_version() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &synthetic::alex_facts(), &[]).await?; // cpic 2026-09, high confidence
    let mut newer = synthetic::alex_facts();
    newer["subject"]["sample_id"] = json!("AR-02");
    newer["provenance"]["db_versions"]["cpic"] = json!("2026-11");
    newer["provenance"]["generated_utc"] = json!("2026-11-01T09:00:00Z");
    let cyp = fact_mut(&mut newer, "CYP2C19");
    cyp["confidence"]["level"] = json!("medium");
    for g in cyp["drug_guidance"].as_array_mut().into_iter().flatten() {
        let drug = g["drug"].as_str().unwrap_or_default().to_string();
        g["recommendation"] = json!(format!("Synthetic newer stand-in for {drug}."));
    }
    e.seed(&mut c, "alex", &newer, &[]).await?;
    let clop = pgx_for_drug(&mut c, alex, "RxNorm:32968", None).await?;
    let ent = entry(&clop, "CYP2C19");
    assert_eq!(ent["confidence"], "high"); // the call from the higher-confidence source
    assert_eq!(ent["guidance_cpic_version"], "2026-11");
    assert!(serde_json::to_string(&ent["guidance"])?.contains("newer stand-in"));
    let found = find(&mut c, alex, &closed(), FindingsQuery::default()).await?;
    let f = found
        .findings
        .iter()
        .find(|x| x["gene"] == "CYP2C19")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&f["n_sources"], &f["guidance_cpic_version"]),
        (&json!(2), &json!("2026-11"))
    );
    Ok(())
}

#[tokio::test]
async fn a_retracted_facts_file_drives_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (doc, _, _) = e.alex_genome(&mut c).await?;
    let p = e.profile("alex");
    assert!(!find(&mut c, p, &open(), ev("E3")).await?.findings.is_empty());
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    let found = find(&mut c, p, &open(), ev("E3")).await?;
    assert!(found.findings.is_empty() && found.assay.is_none(), "{:?}", found.assay);
    assert_eq!(
        found.limitation_codes,
        vec![json!({"code": "no_genome", "assay": null})]
    );
    let pgx = pgx_for_drug(&mut c, p, "clopidogrel", Some(as_of())).await?;
    assert!(
        pgx.iter().all(|x| x["coverage"].is_null() && x["phenotype"].is_null()),
        "{pgx:?}"
    );
    Ok(())
}

/// Two files of Alex hold the same findings: the one of 3 October was retracted later, the one of 2 October stays.
async fn one_file_left(e: &common::Env, c: &mut PgConnection) -> R {
    let mut newest = None;
    for (sample, day) in [("AR-01", 2), ("AR-02", 3)] {
        let mut facts = synthetic::alex_facts();
        facts["subject"]["sample_id"] = json!(sample);
        let at = Utc.with_ymd_and_hms(2026, 10, day, 8, 0, 0).single();
        let (house, alex) = (e.fam.household_id, e.profile("alex"));
        let (doc, _) = synthetic::seed_genome(&mut *c, &e.blobs, house, alex, &facts, &[], "g.json", at).await?;
        newest = Some(doc);
    }
    let q = FindingsQuery {
        as_of: NaiveDate::from_ymd_opt(2026, 10, 5),
        ..gene("CYP2C19")
    };
    let both = find(&mut *c, e.profile("alex"), &closed(), q).await?;
    assert_eq!((both.findings.len(), &both.findings[0]["n_sources"]), (1, &json!(2)));
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(newest)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// A view for a past date answers from the file that is left, not from the one that was retracted later.
#[tokio::test]
async fn a_past_date_keeps_the_finding_of_the_file_that_is_left() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    one_file_left(&e, &mut c).await?;
    let q = FindingsQuery {
        as_of: NaiveDate::from_ymd_opt(2026, 10, 5),
        ..gene("CYP2C19")
    };
    let found = find(&mut c, e.profile("alex"), &closed(), q).await?;
    assert_eq!(genes(&found), ["CYP2C19"], "{:?}", found.not_assessed);
    assert_eq!(found.findings[0]["n_sources"], json!(1));
    Ok(())
}

/// The same for a drug.
#[tokio::test]
async fn a_past_date_keeps_the_drug_response_of_the_file_that_is_left() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    one_file_left(&e, &mut c).await?;
    let past = NaiveDate::from_ymd_opt(2026, 10, 5);
    let found = pgx_for_drug(&mut c, e.profile("alex"), "RxNorm:32968", past).await?;
    let cyp = entry(&found, "CYP2C19");
    assert_eq!(cyp["status"], "found", "{cyp}");
    assert_eq!(cyp["phenotype"], "Intermediate Metabolizer", "{cyp}");
    Ok(())
}

/// A second file holds a copy of a child's finding that the minor rule keeps back. The finding of the first file
/// answers as if the copy were not there: its own row, one source, and the same drug check.
#[tokio::test]
async fn a_hidden_copy_of_a_child_s_finding_changes_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let minor = Gate::new(false, true);
    let mut only = synthetic::lucia_facts();
    if let Some(facts) = only["facts"].as_array_mut() {
        facts.retain(|f| f["gene"] == "TPMT");
    }
    let mut copy = None;
    for (sample, day) in [("LR-01", 2), ("LR-02", 3)] {
        only["subject"]["sample_id"] = json!(sample);
        let at = Utc.with_ymd_and_hms(2026, 10, day, 8, 0, 0).single();
        let house = e.fam.household_id;
        let (doc, _) = synthetic::seed_genome(&mut c, &e.blobs, house, lucia, &only, &[], "g.json", at).await?;
        copy = Some(doc);
    }
    let both = find(&mut c, lucia, &minor, ev("E4")).await?;
    assert_eq!(
        (genes(&both), &both.findings[0]["n_sources"]),
        (vec!["TPMT".to_string()], &json!(2))
    );
    let hidden = sqlx::query(
        "update genome_finding set carrier = true where dataset_id in (select id from genome_dataset where document_id = $1)",
    )
    .bind(copy)
    .execute(&mut *c)
    .await?;
    assert_eq!(hidden.rows_affected(), 1);
    let found = find(&mut c, lucia, &minor, ev("E4")).await?;
    assert_eq!(genes(&found), ["TPMT"]);
    assert_eq!(found.findings[0]["n_sources"], 1);
    assert_eq!(found.findings[0]["source"]["sample_id"], "LR-01");
    // also for a day on which the child is of age
    for day in [as_of(), NaiveDate::from_ymd_opt(2060, 1, 1).unwrap_or_default()] {
        let drug = pgx_for_drug(&mut c, lucia, "mercaptopurine", Some(day)).await?;
        assert_eq!(entry(&drug, "TPMT")["status"], "found", "{day}");
        assert_eq!(entry(&drug, "TPMT")["src"], found.findings[0]["src"], "{day}");
    }
    Ok(())
}

#[tokio::test]
async fn scope_an_e3_winner_does_not_resurrect_a_weaker_chip_copy() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut chip = synthetic::chip_with_rare_brca2();
    let mut genome = chip.clone();
    genome["assay"] = json!({"type":"wgs","build":"GRCh38"});
    let row = fact_mut(&mut genome, "BRCA2");
    row["confidence"]["level"] = json!("high");
    row["evidence"]["level"] = json!("E3");
    for (slug, reverse) in [("alex", false), ("sam", true)] {
        chip["subject"]["sample_id"] = json!(format!("chip-{slug}"));
        genome["subject"]["sample_id"] = json!(format!("wgs-{slug}"));
        let docs = if reverse { [&genome, &chip] } else { [&chip, &genome] };
        for doc in docs {
            e.seed(&mut c, slug, doc, &[]).await?;
        }
        let found = find(&mut c, e.profile(slug), &open(), gene("BRCA2")).await?;
        assert!(found.findings.is_empty(), "{:?}", found.findings);
    }
    Ok(())
}

#[tokio::test]
async fn scope_non_hla_own_guidance_is_preserved() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::sam_facts();
    let row = fact_mut(&mut doc, "CYP2D6");
    row["value"]["phenotype"] = json!("Unknown");
    row["value"]["call_state"] = json!("no_call");
    e.seed(&mut c, "sam", &doc, &[]).await?;
    let found = find(&mut c, e.profile("sam"), &closed(), gene("CYP2D6")).await?;
    assert_eq!(found.findings[0]["drug_guidance"][0]["drug"], "codeine");
    Ok(())
}

/// Two files with one phenotype and another score can mean another dose: the newer text stays with its own file. With
/// the same score it is one result, and the newer text wins.
#[tokio::test]
async fn scope_same_phenotype_takes_newer_guidance_only_with_the_same_score() -> R {
    for (slug, score, newer) in [("sam", 1.5, false), ("alex", 2.0, true)] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut old = synthetic::sam_facts();
        fact_mut(&mut old, "CYP2D6")["confidence"]["level"] = json!("high");
        let mut new = synthetic::sam_facts();
        new["subject"]["sample_id"] = json!("RECENT");
        new["provenance"]["db_versions"]["cpic"] = json!("2026-12");
        fact_mut(&mut new, "CYP2D6")["value"]["activity_score"] = json!(score);
        fact_mut(&mut new, "CYP2D6")["drug_guidance"][0]["recommendation"] = json!("Newer text");
        for doc in [&old, &new] {
            e.seed(&mut c, slug, doc, &[]).await?;
        }
        let found = find(&mut c, e.profile(slug), &closed(), gene("CYP2D6")).await?;
        let f = &found.findings[0];
        assert_eq!(f["activity_score"], 2.0);
        assert_eq!(f["drug_guidance"].as_array().map(Vec::len), Some(1), "{f}");
        assert_eq!(f["drug_guidance"].to_string().contains("Newer text"), newer, "{f}");
        assert_eq!(f["guidance_cpic_version"] == "2026-12", newer, "{f}");
    }
    Ok(())
}

// The same matrix as the rules test, at the actual visibility boundary.
// The column is non-null, so the empty string stands for missing confidence.
#[tokio::test]
async fn a_withheld_positive_changes_none_of_the_marker_pairs() -> R {
    use ownhealth_genome::findings::{drug_rows, finding_out, visible_rows};
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::sam_facts();
    let marker = "HLA-B*58:01";
    doc["facts"] = json!([{
        "id": ownhealth_genome::fact_id("hla","HLA-B",marker), "category":"hla","gene":"HLA-B",
        "value":{"marker":marker,"present":true,"call_state":"alt"},
        "evidence":{"level":"E1","native":"synthetic"}, "confidence":{"level":"high","basis":"synthetic"},
        "sensitivity":{"level":"sensitive"},"summary":"Synthetic.",
        "drug_guidance":[{"drug":"allopurinol","source":"DPWG","level":"A","recommendation":"Hidden text"}]
    }]);
    e.seed(&mut c, "sam", &doc, &[]).await?;
    let hidden = visible_rows(&mut c, e.profile("sam"), None)
        .await?
        .pop()
        .ok_or_else(|| anyhow::anyhow!("missing row"))?;
    assert!(hidden.sensitive);
    let ids = [hidden.dataset_id].into_iter().collect();
    let mut cases = Vec::new();
    for (state, present) in [
        ("alt", true),
        ("ref", false),
        ("unknown", false),
        ("no_call", false),
        ("no_call", true),
    ] {
        for confidence in ["low", "medium", "high", ""] {
            for category in ["hla", "pgx"] {
                let mut row = hidden.clone();
                row.category = category.into();
                row.confidence = confidence.into();
                row.call_state = (state != "unknown").then(|| state.into());
                row.sensitive = false;
                row.src_id = format!("src_g{}", cases.len());
                row.fact.0 = json!({"value":{"marker":marker,"present":present,"call_state":state}});
                cases.push(row);
            }
        }
    }
    // The minor rule also withholds a row that no sensitive tag marks.
    let mut carrier = hidden.clone();
    (carrier.sensitive, carrier.carrier) = (false, true);
    for (hidden, gate) in [(&hidden, closed()), (&carrier, Gate::new(false, true))] {
        for a in &cases {
            for b in &cases {
                let plain = drug_rows(vec![a.clone(), b.clone()], &ids, &gate, |_| 1);
                let extra = drug_rows(vec![a.clone(), hidden.clone(), b.clone()], &ids, &gate, |_| 1);
                assert_eq!(plain.len(), 2);
                assert_eq!(extra.len(), 2);
                for (expected, actual) in plain.iter().zip(&extra) {
                    assert_eq!(finding_out(expected), finding_out(actual));
                }
            }
        }
    }
    Ok(())
}

/// The newest guidance for one finding can sit in a row that the minor rule withholds. A child's drug check then
/// quotes the visible row; an adult's quotes the newest.
#[tokio::test]
async fn a_childs_withheld_row_supplies_no_quote() -> R {
    use ownhealth_genome::findings::{drug_rows, visible_rows};
    let e = env().await?;
    let mut c = e.conn().await?;
    e.seed(&mut c, "sam", &synthetic::sam_facts(), &[]).await?;
    let mut own = visible_rows(&mut c, e.profile("sam"), None)
        .await?
        .into_iter()
        .find(|r| r.gene.as_deref() == Some("CYP2D6"))
        .ok_or_else(|| anyhow::anyhow!("missing row"))?;
    own.confidence = "high".into();
    own.fact.0["drug_guidance"][0]["recommendation"] = json!("Visible text");
    let mut carrier = own.clone();
    carrier.confidence = "medium".into();
    carrier.carrier = true;
    carrier.db_versions.0["cpic"] = json!("2099-01");
    carrier.fact.0["drug_guidance"][0]["recommendation"] = json!("Withheld text");
    let ids = [own.dataset_id].into_iter().collect();
    for (minor, text) in [(true, "Visible text"), (false, "Withheld text")] {
        let rows = drug_rows(
            vec![own.clone(), carrier.clone()],
            &ids,
            &Gate::new(false, minor),
            |_| 1,
        );
        assert_eq!(rows.len(), 1, "minor {minor}");
        assert_eq!(
            rows[0].fact.0["drug_guidance"][0]["recommendation"], text,
            "minor {minor}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn phenotype_with_the_cpic_spelling_keeps_its_markers_guidance() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    let hla = fact_mut(&mut doc, "HLA-B");
    hla["value"] = json!({"marker":"HLA-B*58:01","present":true,"call_state":"alt","phenotype":"*58:01 positive"});
    hla["drug_guidance"][0]["phenotype"] = json!("*58:01 positive");
    hla["drug_guidance"][0]["recommendation"] = json!("Synthetic positive text");
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let found = find(&mut c, e.profile("alex"), &closed(), gene("HLA-B")).await?;
    assert_eq!(found.findings.len(), 1);
    assert!(
        found.findings[0]["drug_guidance"]
            .to_string()
            .contains("Synthetic positive text")
    );
    Ok(())
}

/// An HLA-B row that names no marker, as a facts file gives it.
fn hla_b(value: &Value, confidence: &str, text: Option<&str>) -> Value {
    let guidance = text.map(|t| json!({"drug":"allopurinol","source":"DPWG","level":"A","recommendation":t}));
    json!({
        "id": ownhealth_genome::fact_id("pgx", "HLA-B", "HLA-B"), "category":"pgx", "gene":"HLA-B", "value":value,
        "evidence":{"level":"E1","native":"synthetic"}, "confidence":{"level":confidence,"basis":"synthetic"},
        "sensitivity":{"level":"normal"}, "summary":"Synthetic.",
        "drug_guidance": guidance.into_iter().collect::<Vec<_>>(),
    })
}

/// A phenotype that names one marker is enough for a positive row to keep its own text. A row that names no marker,
/// contradicts itself or was not read has no result that the text could be for.
#[tokio::test]
async fn a_phenotype_that_names_one_marker_keeps_its_own_guidance() -> R {
    for (value, kept) in [
        (json!({"phenotype":"*58:01 positive","call_state":"alt"}), true),
        (json!({"phenotype":"HLA-B*58:01 positive","call_state":"alt"}), true),
        (json!({"phenotype":"Positive","call_state":"alt"}), false),
        (json!({"phenotype":"*58:01 positive","present":false}), false),
        (json!({"phenotype":"*58:01 positive","call_state":"no_call"}), false),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut doc = synthetic::sam_facts();
        doc["facts"] = json!([hla_b(&value, "high", Some("Own text"))]);
        e.seed(&mut c, "sam", &doc, &[]).await?;
        let found = find(&mut c, e.profile("sam"), &closed(), gene("HLA-B")).await?;
        assert_eq!(found.findings.len(), 1, "{value}");
        let quoted = found.findings[0]["drug_guidance"].to_string().contains("Own text");
        assert_eq!(quoted, kept, "{value}: {}", found.findings[0]["drug_guidance"]);
    }
    Ok(())
}

/// A row that names its marker only in the phenotype counts for that marker: it borrows a text from a row with the
/// same result and lends its own, and it takes none for another marker.
#[tokio::test]
async fn a_marker_named_only_by_the_phenotype_borrows_and_lends_for_that_marker() -> R {
    let named = json!({"phenotype":"*58:01 positive","call_state":"alt"});
    let marker = json!({"marker":"HLA-B*57:01","present":true,"call_state":"alt"});
    let same = json!({"marker":"HLA-B*58:01","present":true,"call_state":"alt"});
    for (slug, first, second, want) in [
        (
            "sam",
            hla_b(&named, "high", Some("Own text")),
            hla_b(&marker, "medium", Some("Other text")),
            "Own text",
        ),
        (
            "alex",
            hla_b(&same, "high", None),
            hla_b(&named, "medium", Some("Other text")),
            "Other text",
        ),
        (
            "sam",
            hla_b(&named, "high", Some("Own text")),
            hla_b(&same, "medium", Some("Other text")),
            "Other text",
        ),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        for (n, (fact, version)) in [(first, "2026-09"), (second, "2026-12")].into_iter().enumerate() {
            let mut doc = synthetic::sam_facts();
            doc["subject"]["sample_id"] = json!(format!("NAMED-{n}"));
            doc["provenance"]["db_versions"]["cpic"] = json!(version);
            doc["facts"] = json!([fact]);
            e.seed(&mut c, slug, &doc, &[]).await?;
        }
        let found = find(&mut c, e.profile(slug), &closed(), gene("HLA-B")).await?;
        assert_eq!(found.findings.len(), 1);
        let quoted = &found.findings[0]["drug_guidance"];
        assert_eq!(quoted.as_array().map(Vec::len), Some(1), "{quoted}");
        assert_eq!(quoted[0]["recommendation"]["text"], want, "{quoted}");
    }
    Ok(())
}

/// Two files with one positive marker and one confidence, imported in the order of their sample ids. `levels` are
/// their evidence levels.
async fn two_equal_markers(levels: [&str; 2]) -> anyhow::Result<(common::Env, [String; 2])> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let value = json!({"marker":"HLA-B*58:01","present":true,"call_state":"alt"});
    let mut srcs = [String::new(), String::new()];
    for (n, level) in levels.into_iter().enumerate() {
        let sample = format!("TIE-{n}");
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(sample);
        doc["facts"] = json!([hla_b(&value, "high", None)]);
        doc["facts"][0]["evidence"]["level"] = json!(level);
        e.seed(&mut c, "sam", &doc, &[]).await?;
        let src = "select f.src_id from genome_finding f join genome_dataset d on d.id = f.dataset_id \
                   where d.sample_id = $1";
        srcs[n] = sqlx::query_scalar(src).bind(sample).fetch_one(&mut *c).await?;
    }
    drop(c);
    Ok((e, srcs))
}

/// The first sample id answers for two equal files. The hash of a backup keeps the order of the older releases, in
/// which the newer import answers, so an older backup still verifies (#596).
#[tokio::test]
async fn two_equal_files_are_settled_everywhere_but_in_the_hash_of_a_backup() -> R {
    let (e, [first, newer]) = two_equal_markers(["E1", "E1"]).await?;
    let mut c = e.conn().await?;
    for (for_backup, want) in [(false, &first), (true, &newer)] {
        let q = FindingsQuery {
            for_backup,
            ..gene("HLA-B")
        };
        let found = find(&mut c, e.profile("sam"), &closed(), q).await?;
        assert_eq!(found.findings.len(), 1);
        assert_eq!(found.findings[0]["src"], json!(want), "for a backup: {for_backup}");
    }
    Ok(())
}

/// A file whose result is under the evidence level of the page is not equal to one whose result shows: settling
/// the tie never hides a positive marker that showed (#596).
#[tokio::test]
async fn settling_a_tie_hides_no_result_that_showed() -> R {
    let (e, [_, newer]) = two_equal_markers(["E4", "E1"]).await?;
    let mut c = e.conn().await?;
    let found = find(&mut c, e.profile("sam"), &closed(), gene("HLA-B")).await?;
    let srcs: Vec<&Value> = found.findings.iter().map(|f| &f["src"]).collect();
    assert_eq!(srcs, [&json!(newer)]);
    Ok(())
}

/// A guardian reads a child's genome. Of two equal HLA files, the one with the first sample id is kept back by the
/// minor rule. It settles no tie, lends no text, disagrees with nothing and is not counted: the answer names the
/// other file only (#596).
#[tokio::test]
async fn a_file_kept_back_from_a_guardian_takes_no_part_in_a_tie() -> R {
    let guardian = Gate::new(false, true);
    for hidden_says in [true, false] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        let mut srcs = Vec::new();
        // the hidden file is the newer import and has the newer guideline data, so it would win by any order
        for (sample, version, present, text) in [
            ("TIE-1", "2026-09", true, "Open text"),
            ("TIE-0", "2026-12", hidden_says, "Kept back text"),
        ] {
            let state = if present { "alt" } else { "ref" };
            let value = json!({"marker":"HLA-B*58:01","present":present,"call_state":state});
            let mut doc = synthetic::lucia_facts();
            doc["subject"]["sample_id"] = json!(sample);
            doc["provenance"]["db_versions"]["cpic"] = json!(version);
            doc["facts"] = json!([hla_b(&value, "high", Some(text))]);
            e.seed(&mut c, "lucia", &doc, &[]).await?;
            let src = "select f.src_id from genome_finding f join genome_dataset d on d.id = f.dataset_id \
                       where d.sample_id = $1";
            let src: String = sqlx::query_scalar(src).bind(sample).fetch_one(&mut *c).await?;
            srcs.push(src);
        }
        let (open, hidden) = (&srcs[0], &srcs[1]);
        if hidden_says {
            // the control: while both show, the first sample id answers
            let found = find(&mut c, lucia, &guardian, gene("HLA-B")).await?;
            assert_eq!(found.findings[0]["src"], json!(hidden));
        }
        let kept_back = sqlx::query("update genome_finding set carrier = true where src_id = $1")
            .bind(hidden)
            .execute(&mut *c)
            .await?;
        assert_eq!(kept_back.rows_affected(), 1);

        let found = find(&mut c, lucia, &guardian, gene("HLA-B")).await?;
        assert_eq!(found.findings.len(), 1, "hidden says {hidden_says}");
        let f = &found.findings[0];
        assert_eq!((&f["src"], &f["guidance_src"]), (&json!(open), &json!(open)), "{f}");
        assert_eq!(f["n_sources"], 1, "{f}");
        let calls = ownhealth_genome::hla_positives(&found.hla_rows);
        assert_eq!(calls.len(), 1, "hidden says {hidden_says}");
        assert!(!calls[0].1.negative, "the kept back file disagrees with nothing");
        let drug = pgx_for_drug(&mut c, lucia, "allopurinol", None).await?;
        assert_eq!(entry(&drug, "HLA-B")["src"], json!(open), "{drug:?}");
        let read = format!(
            "{} {:?} {}",
            serde_json::to_string(&found)?,
            found.hla_rows,
            json!(drug)
        );
        assert!(read.contains(open.as_str()) && read.contains("Open text"), "{read}");
        assert!(
            !read.contains(hidden.as_str()) && !read.contains("Kept back text"),
            "{read}"
        );
    }
    Ok(())
}
