//! A genome finding whose site was not read drives nothing in the rules: no gene and medicine flag, no lab to
//! measure, no badge or count on the overview, no row in the doctor summary. Made-up findings.

mod common;

use common::{Seeded, as_of, seeded};
use ownhealth_core::access::all_scopes;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_rules::{build_state, dashboard, summary};
use serde_json::{Value, json};

type R = anyhow::Result<()>;

/// `alt` is the control: with it every reader below must name the finding.
const STATES: [(&str, bool); 4] = [
    ("alt", true),
    ("no_call", false),
    ("not_on_array", false),
    ("not_covered", false),
];

/// Give every finding of `slug` in `gene` this call state.
fn state_of(s: &Seeded, slug: &str, gene: &str, state: &str) {
    let mut rows = s.findings(slug);
    for f in rows.iter_mut().filter(|f| f["gene"] == gene) {
        f["call_state"] = json!(state);
    }
    s.set_findings(slug, rows);
}

#[tokio::test]
async fn an_unread_finding_raises_no_flag_and_no_badge() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = s.pid("alex");
    for (state, read) in STATES {
        state_of(&s, "alex", "SLCO1B1", state);
        let body = build_state(&mut tx, pid, as_of(), None).await?;
        let flagged = body["flags"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|f| f["reason"] == "GENE_DRUG" && f["gene"] == "SLCO1B1");
        assert_eq!(flagged, read, "{state}: {}", body["flags"]);

        let page = dashboard(&mut tx, pid, as_of(), "en", &all_scopes()).await?;
        let badged = page["medications"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["pgx"]["gene"] == "SLCO1B1");
        assert_eq!(badged, read, "{state}: {}", page["medications"]);
        let chips = page["genome"]["chips"].to_string();
        assert_eq!(chips.contains("SLCO1B1"), read, "{state}: {chips}");
        assert!(chips.contains("CYP2C19"), "a finding that was read stays: {chips}");
    }
    Ok(())
}

#[tokio::test]
async fn an_unread_finding_asks_for_no_lab() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = s.pid("carmen");
    let med = RecordIn::from_json(
        "medication",
        json!({"profile_id": pid, "name": "Azathioprine", "started": "2026-09-01"}),
    )?;
    add_record(
        &mut tx,
        &med,
        &SrcRef::New(SrcIn::new("manual")),
        RecordOptions::new("person"),
    )
    .await?;
    s.set_findings(
        "carmen",
        vec![
            json!({"category": "pgx", "gene": "TPMT", "phenotype": "Intermediate Metabolizer", "evidence": "E1",
                   "src": "src_g61"}),
        ],
    );
    for (state, read) in STATES {
        state_of(&s, "carmen", "TPMT", state);
        let body: Value = build_state(&mut tx, pid, as_of(), None).await?;
        let asked = body.to_string().contains("genelab.thiopurine.blood_count");
        assert_eq!(asked, read, "{state}: {body}");
    }
    Ok(())
}

#[tokio::test]
async fn an_unread_finding_is_no_row_of_the_doctor_summary() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let opts = summary::Options {
        lang: "en".into(),
        specialty: "gp".into(),
        sensitive_open: false,
        as_of: as_of(),
    };
    for (state, read) in STATES {
        state_of(&s, "alex", "SLCO1B1", state);
        let sheet = summary::build(&mut tx, s.pid("alex"), &all_scopes(), &opts).await?;
        let genome = sheet["genome"].to_string();
        assert_eq!(genome.contains("SLCO1B1"), read, "{state}: {genome}");
        assert!(genome.contains("CYP2C19"), "a finding that was read stays: {genome}");
    }
    Ok(())
}
