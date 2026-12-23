//! The minor rule must not say that a child has a hidden result (#561). Two children have the same genome file, but
//! one file also holds results the rule keeps back. Every answer is the same for both. All data is made up.

use axum::body::{Body, to_bytes};
use http::{Request, StatusCode, header};
use ownhealth_api::routes::genome::{self, events::events};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, all_scopes};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic, withdrawal};
use regex::Regex;
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    fam: Family,
    token: String,
}

async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let token = create_token(
        &mut c,
        &TokenIn {
            user_id: fam.user("alex"),
            label: "test agent",
            profile_ids: vec![fam.profile("lucia"), fam.profile("alex")],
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
    drop(c);
    Ok(Env {
        db,
        _dir: dir,
        rt,
        fam,
        token,
    })
}

/// A drug-response call in CFTR: the minor rule keeps it back.
fn hidden_call() -> Value {
    json!({
        "id": fact_id("pgx", "CFTR", "CFTR"),
        "category": "pgx",
        "gene": "CFTR",
        "variants": [{
            "chrom": "chr7", "pos": 117_559_590, "ref": "ATCT", "alt": "A", "rsid": "rs113993960",
            "vrs_id": synthetic::vrs_id("chr7", 117_559_590, "ATCT", "A"),
            "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
        }],
        "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
        "summary": "A made-up drug-response call.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

impl Env {
    /// The child's genome file, with the results the rule keeps back or without them.
    async fn child(&self, hidden: bool) -> R {
        let lucia = self.fam.profile("lucia");
        let mut doc = synthetic::lucia_facts();
        // the gene of the hidden results was read: a file without a call in it says so
        if let Some(coverage) = doc["coverage"].as_array_mut() {
            coverage.push(json!({"scope": "gene", "id": "CFTR", "panel": "cpic", "state": "assessed"}));
        }
        if let Some(facts) = doc["facts"].as_array_mut() {
            if hidden {
                facts.push(hidden_call());
            } else {
                facts.retain(|f| f["gene"] == "TPMT");
            }
        }
        let mut c = self.db.pool.acquire().await?;
        let (house, name) = (self.fam.household_id, "genome-facts.json");
        synthetic::seed_genome(&mut c, &self.rt.blobs, house, lucia, &doc, &[], name, None).await?;
        if !hidden {
            return Ok(());
        }
        // one hidden result changed in ClinVar, and one was withdrawn
        sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, id, 999001, \
             'significance_changed', 'CFTR', false, false, true, '{}', '{\"class\": \"plp\", \"stars\": 2}', \
             '2026-10-05', '2026-10-12', false, null from genome_dataset where profile_id = $1",
        )
        .bind(lucia)
        .execute(&mut *c)
        .await?;
        withdrawal::withdraw(&mut c, lucia, &hidden_id("APOE"), "a made-up reason", None).await?;
        Ok(())
    }

    fn guardian(&self) -> Principal {
        Principal::session(self.fam.user("alex"), self.fam.household_id)
    }

    async fn tool(&self, name: &str, args: Value) -> anyhow::Result<Value> {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args,
                       "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                 "io.modelcontextprotocol/clientCapabilities": {}}}});
        let req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", name)
            .body(Body::from(call.to_string()))?;
        let res = ownhealth_mcp::router(self.rt.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await?)?;
        Ok(body["result"]["structuredContent"].clone())
    }

    /// Every answer about the child's genome, by name.
    async fn answers(&self) -> anyhow::Result<Vec<(String, Value)>> {
        let (rt, who) = (&self.rt, self.guardian());
        let failed = |e| anyhow::anyhow!("{e:?}");
        let mut out = Vec::new();
        for level in ["E2", "E4"] {
            let page = genome::overview(rt, &who, "lucia", Some(level)).await.map_err(failed)?;
            out.push((format!("page {level}"), page));
        }
        let changes = events(rt, &who, "lucia").await.map_err(failed)?;
        out.push(("page changes".into(), changes));
        let withdrawn = genome::withdrawn(rt, &who, "lucia").await.map_err(failed)?;
        out.push(("page withdrawn".into(), withdrawn));

        let mut c = self.db.pool.acquire().await?;
        let lucia = self.fam.profile("lucia");
        let day = chrono::Utc::now().date_naive();
        let opts = ownhealth_rules::summary::Options {
            lang: "en".into(),
            specialty: "gp".into(),
            sensitive_open: true,
            as_of: day,
        };
        let sheet = ownhealth_rules::summary::build(&mut c, lucia, &all_scopes(), &opts).await?;
        out.push((
            "printed summary".into(),
            json!({"genome": sheet["genome"], "withheld": sheet["withheld"]}),
        ));
        let home = ownhealth_rules::dashboard(&mut c, lucia, day, "en", &all_scopes()).await?;
        out.push(("home page".into(), home["genome"].clone()));
        drop(c);

        for query in [
            json!({}),
            json!({"min_evidence": "E4"}),
            json!({"gene": "CFTR"}),
            json!({"gene": "APOE"}),
            json!({"gene": "TPMT"}),
            json!({"category": "carrier"}),
            json!({"category": "pgx"}),
            json!({"category": "prs"}),
            json!({"category": "carrier", "gene": "CFTR"}),
        ] {
            let mut args = query.clone();
            args["profile"] = json!("lucia");
            let found = self.tool("get_genome_findings", args).await?;
            assert_eq!(found["withheld"]["minor_rule"], 1, "{query}: {found}");
            out.push((format!("agent findings {query}"), found));
        }
        for (name, args) in [
            ("list_genome_comparisons", json!({"profile": "lucia", "view": "events"})),
            (
                "list_genome_comparisons",
                json!({"profile": "lucia", "view": "datasets"}),
            ),
            ("check_drug", json!({"profile": "lucia", "drug": "ivacaftor"})),
            ("lookup_variant", json!({"profile": "lucia", "rsid": "rs113993960"})),
        ] {
            let what = format!("agent {name} {args}");
            out.push((what, self.tool(name, args).await?));
        }
        let status = self.tool("get_health_status", json!({"profile": "lucia"})).await?;
        out.push(("agent health status".into(), status["withheld"].clone()));

        // a hidden result by its id, beside an id that is no result
        for (what, id) in [
            ("on file or not", hidden_id("CFTR")),
            ("withdrawn or not", hidden_id("APOE")),
        ] {
            for reason in ["a made-up reason", ""] {
                let r = genome::withdraw_finding(rt, &who, "lucia", &id, reason).await;
                out.push((format!("withdraw {what} {reason:?}"), json!(format!("{r:?}"))));
            }
            let r = genome::restore_finding(rt, &who, "lucia", &id, Uuid::nil()).await;
            out.push((format!("restore {what}"), json!(format!("{r:?}"))));
        }
        Ok(out.into_iter().map(|(k, v)| (k, same_words(v))).collect())
    }
}

/// The id of a result the rule keeps back.
fn hidden_id(gene: &str) -> String {
    let facts = synthetic::lucia_facts();
    let own = |f: &&Value| f["gene"] == gene;
    let fact = facts["facts"].as_array().into_iter().flatten().find(own);
    fact.and_then(|f| f["id"].as_str()).unwrap_or_default().to_string()
}

/// The answer without what differs between any two databases: row ids, source ids and times.
fn same_words(v: Value) -> Value {
    const OWN: [&str; 6] = [
        "src",
        "imported_at",
        "generated_at",
        "created_at",
        "budget",
        "raw_files",
    ];
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(k, v)| {
                    let row = k == "id" && !v.as_str().is_some_and(|id| id.starts_with("f_"));
                    !row && !OWN.contains(&k.as_str())
                })
                .map(|(k, v)| (k, same_words(v)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(same_words).collect()),
        Value::String(s) => {
            let src = Regex::new("src_[0-9a-z_]+").map_or(s.clone(), |r| r.replace_all(&s, "src").into_owned());
            json!(src)
        }
        other => other,
    }
}

#[tokio::test]
async fn a_child_with_a_hidden_result_and_one_without_get_the_same_answers() -> R {
    let (with, without) = (env().await?, env().await?);
    with.child(true).await?;
    without.child(false).await?;
    // the results are on file, and the rule keeps them back
    let hidden: i64 =
        sqlx::query_scalar("select count(*) from genome_finding where sensitive or adult_onset or carrier")
            .fetch_one(&with.db.pool)
            .await?;
    assert!(hidden >= 3, "{hidden}");
    let (a, b) = (with.answers().await?, without.answers().await?);
    assert_eq!(a.len(), b.len());
    let differ: Vec<String> = a
        .iter()
        .zip(&b)
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("{}\n  with a hidden result: {}\n  without one: {}", a.0, a.1, b.1))
        .collect();
    assert!(
        differ.is_empty(),
        "{} answers differ:\n{}",
        differ.len(),
        differ.join("\n")
    );
    Ok(())
}

/// 1 says that the rule applies to the person: a child without a genome file has it, an adult does not.
#[tokio::test]
async fn the_field_says_whether_the_rule_applies_to_the_person() -> R {
    let e = env().await?;
    for (who, applies) in [("lucia", 1), ("alex", 0)] {
        let page = genome::overview(&e.rt, &e.guardian(), who, None)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(page["withheld"]["minor_rule"], applies, "{who}: {page}");
        let found = e.tool("get_genome_findings", json!({"profile": who})).await?;
        assert_eq!(found["withheld"]["minor_rule"], applies, "{who}: {found}");
    }
    Ok(())
}
