//! REST: the Genome screen's PGx gene grid (v0.3). Every CPIC gene answers with its call or why there
//! is none, and names the current medicines from the records that CPIC ties to it; a reader without
//! read:records gets `meds: null`, never an empty list that reads as "no medicine".

use axum::body::{Body, to_bytes};
use http::{Request, header};
use ownhealth_api::routes::genome;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, PrincipalKind, all_scopes, scope_set, set_genome_switches};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
use serde_json::{Value, json};
use tower::ServiceExt;

type R = anyhow::Result<()>;

fn row<'a>(body: &'a Value, gene: &str) -> &'a Value {
    body["pgx_grid"]
        .as_array()
        .and_then(|g| g.iter().find(|r| r["gene"] == gene))
        .unwrap_or_else(|| panic!("no {gene} row in {}", body["pgx_grid"]))
}

/// What `get_health_status` answers an agent about Alex.
async fn agent_status(rt: &Runtime, fam: &Family) -> anyhow::Result<Value> {
    let token = create_token(
        &mut *rt.pool.acquire().await?,
        &TokenIn {
            user_id: fam.user("alex"),
            label: "test agent",
            profile_ids: vec![fam.profile("alex")],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "get_health_status", "arguments": {"profile": "alex"},
        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                  "io.modelcontextprotocol/clientCapabilities": {}},
    }});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", "get_health_status")
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(rt.clone()).oneshot(req).await?;
    let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await?)?;
    Ok(body["result"]["structuredContent"].clone())
}

#[tokio::test]
async fn the_grid_names_each_gene_and_the_current_medicines_it_touches() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &synthetic::alex_facts(),
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(alex);
    src.actor_kind = "system".into();
    for (name, started) in [("Omeprazole 20 mg", "2026-04-01"), ("Paracetamol 1 g", "2026-05-01")] {
        let med = RecordIn::from_json(
            "medication",
            json!({"profile_id": alex, "name": name, "started": started}),
        )?;
        add_record(&mut c, &med, &SrcRef::New(src.clone()), RecordOptions::new("person")).await?;
    }
    // the code is simvastatin's and the name is clopidogrel's: listed under the genes of both (#525)
    let both = RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "name": "Plavix", "started": "2026-01-01", "code_system": "rxnorm", "code": "36567"}),
    )?;
    add_record(&mut c, &both, &SrcRef::New(src.clone()), RecordOptions::new("person")).await?;
    drop(c);

    let person = Principal::session(fam.user("alex"), fam.household_id);
    let body = genome::overview(&rt, &person, "alex", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let cyp = row(&body, "CYP2C19");
    assert_eq!(
        (&cyp["status"], &cyp["diplotype"], &cyp["actionable"]),
        (&json!("found"), &json!("*1/*2"), &json!(true))
    );
    assert_eq!(cyp["meds"][0]["name"], "Omeprazole 20 mg", "{cyp}");
    assert!(cyp["meds"][0].get("identity_conflict").is_none(), "{cyp}");
    assert!(
        cyp["meds"][0]["src"].as_str().is_some_and(|s| s.starts_with("src_")),
        "{cyp}"
    );
    // paracetamol has no CPIC gene; CYP3A5 guides no current medicine here
    assert_eq!(row(&body, "CYP3A5")["meds"], json!([]));
    for gene in ["CYP2C19", "SLCO1B1"] {
        let meds = &row(&body, gene)["meds"];
        assert!(
            meds.as_array().is_some_and(|m| m.iter().any(|m| {
                m["name"] == "Plavix"
                    && m["identity_conflict"] == json!({"code_drug": "simvastatin", "text_drug": "clopidogrel"})
            })),
            "{gene}: {meds}"
        );
    }
    assert!(!body["pgx_grid"].to_string().contains("Paracetamol"));
    // an agent reads the same mark on the warning for the drug of the name
    let status = agent_status(&rt, &fam).await?;
    let flags = status["data"]["flags"].as_array().cloned().unwrap_or_default();
    let warning = flags.iter().find(|f| f["rule"] == "pgx.cyp2c19.clopidogrel");
    assert_eq!(
        warning.map(|f| &f["identity_conflict"]),
        Some(&json!({"code_drug": "simvastatin", "text_drug": "clopidogrel"})),
        "{status}"
    );
    // a CPIC gene with an assessed coverage entry and no call is unknown
    let cyp3a5 = row(&body, "CYP3A5");
    assert_eq!(
        (&cyp3a5["status"], &cyp3a5["coverage"]["state"]),
        (&json!("not_assessed"), &json!("assessed"))
    );
    // the demo was called with PharmCAT 3.1.0: an older minor than the shipped release
    let steps: Vec<&Value> = cyp["stale"]["rerun_steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| &s["step"])
        .collect();
    assert_eq!(steps, [&json!(36), &json!(7), &json!(27)], "{cyp}");
    // the tile counts the same actionable calls the grid frames
    let framed = body["pgx_grid"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["actionable"] == true && !r["gene"].as_str().unwrap_or_default().starts_with("HLA-"))
        .count();
    let tile = body["tiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|t| t["key"] == "pgx")
        .cloned()
        .unwrap_or_default();
    assert_eq!((tile["actionable"].as_u64(), framed), (Some(3), 3), "{tile}");
    // the audit names every src the overview returned, the medicines of the grid too
    let src_ids: Option<Vec<String>> = sqlx::query_scalar(
        "select src_ids from audit_event where profile_id = $1 and tool = 'GET /api/profiles/{p}/genome' order by id desc limit 1",
    )
    .bind(alex)
    .fetch_one(&db.pool)
    .await?;
    let med_src = cyp["meds"][0]["src"].as_str().unwrap_or("none");
    assert!(
        src_ids.is_some_and(|s| s.iter().any(|x| x == med_src)),
        "{med_src} not audited"
    );

    // an agent with read:genome alone sees the calls, not the medicines
    {
        let mut c = db.pool.acquire().await?;
        set_genome_switches(&mut c, alex, None, Some(true)).await?;
    }
    let mut agent = Principal::session(fam.user("alex"), fam.household_id);
    agent.kind = PrincipalKind::Token;
    agent.scopes = scope_set(["read:genome"]);
    agent.token_label = Some("test agent".into());
    let body = genome::overview(&rt, &agent, "alex", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let cyp = row(&body, "CYP2C19");
    assert_eq!((&cyp["status"], &cyp["meds"]), (&json!("found"), &Value::Null));
    assert!(!body.to_string().contains("Omeprazole"));
    Ok(())
}

/// The grid answers each gene whatever evidence level the table below it shows: a PGx call under the
/// reader's min_evidence is still a call, never "assessed, no call in the file".
#[tokio::test]
async fn the_grid_keeps_a_call_the_table_filters_out_by_evidence() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let mut facts = synthetic::alex_facts();
    for f in facts["facts"].as_array_mut().into_iter().flatten() {
        if f["category"] == "pgx" {
            f["evidence"]["level"] = json!("E2");
        }
    }
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &facts,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    drop(c);
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let body = genome::overview(&rt, &person, "alex", Some("E1"))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert!(
        !body["findings"].to_string().contains("CYP2D6"),
        "the table filters it out"
    );
    let cyp = row(&body, "CYP2D6");
    assert_eq!(
        (&cyp["status"], &cyp["diplotype"]),
        (&json!("found"), &json!("*1/*41")),
        "{cyp}"
    );
    // no PGx call reaches the table, yet the PGx tile stays and counts the actionable calls the grid frames
    assert_eq!(row(&body, "CYP2C19")["actionable"], true);
    let framed = body["pgx_grid"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["actionable"] == true && !r["gene"].as_str().unwrap_or_default().starts_with("HLA-"))
        .count();
    let tile = body["tiles"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["key"] == "pgx"))
        .cloned();
    assert_eq!(
        tile.map(|t| t["actionable"].clone()),
        Some(json!(framed)),
        "{}",
        body["tiles"]
    );
    // the audit names the src of the call the grid shows
    let src_ids: Option<Vec<String>> = sqlx::query_scalar(
        "select src_ids from audit_event where profile_id = $1 and tool = 'GET /api/profiles/{p}/genome' order by id desc limit 1",
    )
    .bind(alex)
    .fetch_one(&db.pool)
    .await?;
    let src = cyp["src"].as_str().unwrap_or("none");
    assert!(src_ids.is_some_and(|s| s.iter().any(|x| x == src)), "{src} not audited");
    Ok(())
}

/// A gene's box shows one call's src, but the audit names the src of every call the grid read: here a
/// second HLA-B marker from a chip at E3, below the table's level E1.
#[tokio::test]
async fn the_audit_names_every_src_the_grid_read() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let wgs = synthetic::alex_facts();
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &wgs,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    let mut chip = synthetic::alex_facts();
    chip["subject"]["sample_id"] = json!("alex-chip-synthetic");
    chip["assay"] = json!({"type": "chip", "build": "GRCh38", "platform": "consumer array (synthetic)"});
    let mut hla = wgs["facts"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["category"] == "hla").cloned())
        .unwrap_or_default();
    hla["id"] = json!(ownhealth_genome::schema::fact_id("hla", "HLA-B", "HLA-B*15:02"));
    hla["value"]["marker"] = json!("HLA-B*15:02");
    hla["evidence"]["level"] = json!("E3");
    hla["confidence"]["level"] = json!("low");
    chip["facts"] = json!([hla]);
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &chip,
        &[],
        "chip-facts.json",
        None,
    )
    .await?;
    let srcs: Vec<String> = sqlx::query_scalar(
        "select f.src_id from genome_finding f join genome_dataset d on d.id = f.dataset_id \
         where d.profile_id = $1 and d.status = 'current' and f.status = 'current' and f.gene = 'HLA-B'",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    drop(c);
    assert_eq!(srcs.len(), 2, "both HLA-B calls are current: {srcs:?}");
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let body = genome::overview(&rt, &person, "alex", Some("E1"))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let hla_b = row(&body, "HLA-B");
    assert_eq!(hla_b["markers"].as_array().map(Vec::len), Some(2), "{hla_b}");
    let audited: Option<Vec<String>> = sqlx::query_scalar(
        "select src_ids from audit_event where profile_id = $1 and tool = 'GET /api/profiles/{p}/genome' order by id desc limit 1",
    )
    .bind(alex)
    .fetch_one(&db.pool)
    .await?;
    let audited = audited.unwrap_or_default();
    for s in &srcs {
        assert!(audited.contains(s), "{s} not audited in {audited:?}");
    }
    Ok(())
}

/// E4 is hidden until the reader asks for it (genomics.md 3): at the default level an E4 or
/// hidden-by-default PGx call is neither shown, framed nor counted in the PGx tile. A CPIC gene whose
/// only call is hidden this way reads "withheld", never "assessed, no call in the file".
#[tokio::test]
async fn an_e4_call_stays_hidden_in_the_grid_until_the_reader_asks_for_e4() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let mut facts = synthetic::alex_facts();
    let list = facts["facts"].as_array_mut().expect("facts");
    let mut extra = list.iter().find(|f| f["gene"] == "CYP2C19").cloned().expect("CYP2C19");
    extra["id"] = json!(ownhealth_genome::schema::fact_id("pgx", "CYP1A2", "CYP1A2"));
    extra["gene"] = json!("CYP1A2");
    extra["value"] = json!({"diplotype": "*1F/*1F", "phenotype": "Ultrarapid Metabolizer"});
    extra["summary"] = json!("CYP1A2 *1F/*1F: Ultrarapid Metabolizer.");
    extra["evidence"]["level"] = json!("E4");
    extra["hidden_by_default"] = json!(true);
    list.push(extra);
    for f in list.iter_mut().filter(|f| f["gene"] == "CYP2D6") {
        f["evidence"]["level"] = json!("E4");
    }
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &facts,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    drop(c);
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let pgx_tile = |body: &Value| {
        body["tiles"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["key"] == "pgx"))
            .map(|t| t["actionable"].clone())
    };

    let body = genome::overview(&rt, &person, "alex", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let grid = body["pgx_grid"].to_string();
    assert!(!grid.contains("CYP1A2") && !grid.contains("*1F"), "{grid}");
    let cyp2d6 = row(&body, "CYP2D6");
    assert_eq!(
        (&cyp2d6["status"], &cyp2d6["diplotype"], &cyp2d6["actionable"]),
        (&json!("withheld"), &Value::Null, &json!(false)),
        "{cyp2d6}"
    );
    assert_eq!(pgx_tile(&body), Some(json!(3)), "{}", body["tiles"]);

    // asked for E4, the hidden call is there, with its evidence for the badge
    let body = genome::overview(&rt, &person, "alex", Some("E4"))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let cyp1a2 = row(&body, "CYP1A2");
    assert_eq!(
        (&cyp1a2["status"], &cyp1a2["evidence"]),
        (&json!("found"), &json!("E4")),
        "{cyp1a2}"
    );
    assert_eq!(row(&body, "CYP2D6")["status"], "found");
    Ok(())
}

/// A finding whose site was not read is no result: the table lists it with its call state, no tile counts it.
#[tokio::test]
async fn a_tile_counts_no_finding_that_was_not_read() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let alex = fam.profile("alex");
    let mut tiles = Vec::new();
    for state in ["alt", "no_call"] {
        let mut facts = synthetic::alex_facts();
        for f in facts["facts"].as_array_mut().into_iter().flatten() {
            if f["gene"] == "CYP2C19" {
                f["variants"] = json!([]);
                f["value"]["call_state"] = json!(state);
            }
        }
        let name = format!("{state}.json");
        // the second file is a re-run of the first, so it replaces it
        facts["provenance"]["generated_utc"] = json!(if state == "alt" {
            "2026-10-02T09:15:00Z"
        } else {
            "2026-10-03T09:15:00Z"
        });
        synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, alex, &facts, &[], &name, None).await?;
        let body = genome::overview(&rt, &person, "alex", None)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let listed = body["findings"].to_string().contains("CYP2C19");
        assert!(listed, "{state}: the table lists the finding");
        let tile = body["tiles"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["key"] == "pgx"))
            .cloned()
            .unwrap_or_default();
        let count: usize = tile["value"].as_str().unwrap_or_default().parse()?;
        tiles.push((count, tile["genes"].to_string().contains("CYP2C19")));
    }
    let read = tiles[0].0;
    assert_eq!(tiles, [(read, true), (read - 1, false)]);
    Ok(())
}

/// A gene box shows every HLA marker it read, so the box is Stale when any of them is: here the WGS
/// call was made with the newest PharmCAT and CPIC, and a second HLA-B marker from a chip with an
/// older PharmCAT.
#[tokio::test]
async fn a_box_is_stale_when_any_marker_it_shows_is_stale() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let mut wgs = synthetic::alex_facts();
    wgs["provenance"]["db_versions"]["pharmcat"] = json!("3.4.0");
    wgs["provenance"]["db_versions"]["cpic"] = json!("2026-11");
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &wgs,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    let mut chip = synthetic::alex_facts();
    chip["subject"]["sample_id"] = json!("alex-chip-synthetic");
    chip["assay"] = json!({"type": "chip", "build": "GRCh38", "platform": "consumer array (synthetic)"});
    let mut hla = wgs["facts"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["category"] == "hla").cloned())
        .unwrap_or_default();
    hla["id"] = json!(ownhealth_genome::schema::fact_id("hla", "HLA-B", "HLA-B*15:02"));
    hla["value"]["marker"] = json!("HLA-B*15:02");
    hla["evidence"]["level"] = json!("E3");
    hla["confidence"]["level"] = json!("low");
    chip["facts"] = json!([hla]);
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &chip,
        &[],
        "chip-facts.json",
        None,
    )
    .await?;
    drop(c);
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let body = genome::overview(&rt, &person, "alex", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert!(row(&body, "CYP2C19")["stale"].is_null(), "the WGS calls are current");
    let hla_b = row(&body, "HLA-B");
    assert_eq!(hla_b["markers"].as_array().map(Vec::len), Some(2), "{hla_b}");
    assert_eq!(hla_b["stale"]["by"], json!(["PharmCAT 3.4.0"]), "{hla_b}");
    Ok(())
}

/// Two samples may spell one open reading frame gene in two ways: the overview names the gene once, as HGNC
/// writes it, and still counts both findings.
#[tokio::test]
async fn a_gene_spelled_two_ways_is_named_once_in_the_overview() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    for (gene, pos, sample) in [("C19ORF12", 29_700_000, "AR-01"), ("C19orf12", 29_700_001, "AR-02")] {
        let vrs = synthetic::vrs_id("chr19", pos, "A", "G");
        let mut facts = synthetic::alex_facts();
        facts["subject"]["sample_id"] = json!(sample);
        let list = facts["facts"].as_array_mut().expect("facts");
        list.retain(|f| f["category"] != "carrier");
        list.push(json!({
            "id": ownhealth_genome::schema::fact_id("carrier", gene, &vrs),
            "category": "carrier",
            "gene": gene,
            "variants": [{"chrom": "chr19", "pos": pos, "ref": "A", "alt": "G", "vrs_id": vrs,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "One copy of a made-up variant (synthetic).",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        }));
        let name = format!("{sample}.json");
        synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, alex, &facts, &[], &name, None).await?;
    }
    drop(c);
    let person = Principal::session(fam.user("alex"), fam.household_id);
    let body = genome::overview(&rt, &person, "alex", None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let tile = body["tiles"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["key"] == "carrier"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&tile["value"], &tile["genes"]),
        (&json!("2"), &json!("C19orf12")),
        "{tile}"
    );
    Ok(())
}
