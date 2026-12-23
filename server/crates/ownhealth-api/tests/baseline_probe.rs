//! Two sequences in which one ClinVar record stands at two variants of a person. All data is made up.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{clinvar, synthetic, withdrawal};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type Site = (&'static str, i64, &'static str, &'static str);
const ONE: Site = ("1", 97450058, "C", "T");
const TWO: Site = ("1", 97515787, "A", "C");

fn made_up(category: &str, at: Site) -> Value {
    let chrom = format!("chr{}", at.0);
    let vrs = synthetic::vrs_id(&chrom, at.1, at.2, at.3);
    let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
    let mut fact = json!({
        "id": ownhealth_genome::fact_id(category, "DPYD", key), "category": category, "gene": "DPYD",
        "variants": [{"chrom": chrom, "pos": at.1, "ref": at.2, "alt": at.3, "vrs_id": vrs,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}});
    if category == "pgx" {
        fact["value"] = json!({"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"});
    } else {
        fact["evidence"]["clinvar_stars"] = json!(2);
        fact["condition"] = json!({"name": "A made-up condition", "inheritance": "AD"});
    }
    fact
}

/// What happens before each release: `-A`, `+A`, `-B`, `+B` withdraw and restore, `age` is coming of age.
struct Plan {
    name: &'static str,
    steps: Vec<(Vec<&'static str>, Site, &'static str)>,
}

fn plans() -> Vec<Plan> {
    let (p, b, v) = ("Pathogenic", "Benign", "Uncertain_significance");
    vec![
        Plan {
            name: "case 1",
            steps: vec![
                (vec![], TWO, p),
                (vec!["-B"], TWO, b),
                (vec!["-A"], ONE, v),
                (vec!["age", "+A", "+B"], TWO, v),
            ],
        },
        Plan {
            name: "case 2",
            steps: vec![
                (vec![], ONE, b),
                (vec!["-A"], TWO, p),
                (vec![], TWO, p),
                (vec!["age"], TWO, p),
            ],
        },
        Plan {
            name: "case 2, of age before the third release",
            steps: vec![
                (vec![], ONE, b),
                (vec!["-A"], TWO, p),
                (vec!["age"], TWO, p),
                (vec![], TWO, p),
            ],
        },
    ]
}

/// Run one plan. The answer: what the reader sees after each release, and all that is on file at the end.
async fn run(plan: &Plan, with_b: bool, adult: bool) -> anyhow::Result<(Vec<Value>, Value)> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = false;
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let lucia = fam.profile("lucia");
    let grow = "update profile set birth_date = (now() - interval '30 years')::date where id = $1";
    if adult {
        sqlx::query(grow).bind(lucia).execute(&mut *c).await?;
    }
    let (a, b) = (made_up("pgx", ONE), made_up("carrier", TWO));
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = if with_b { json!([a, b]) } else { json!([a]) };
    synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, lucia, &doc, &[], "g.json", None).await?;
    let secret = sessions::create_session_with(&mut c, fam.user("alex"), None, None, "passkey", Some(false)).await?;
    let read = async |uri: &str| -> anyhow::Result<Value> {
        let req = Request::get(uri).header("cookie", format!("{}={secret}", sessions::COOKIE));
        let res = app.clone().oneshot(req.body(Body::empty())?).await?;
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 24).await?;
        assert_eq!(status, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&body));
        Ok(serde_json::from_slice(&body)?)
    };
    let who = match (adult, with_b) {
        (true, _) => "adult all along, A and B",
        (_, true) => "minor, A and B",
        _ => "minor, A alone",
    };
    let mut seen = Vec::new();
    for (n, (before, site, class)) in plan.steps.iter().enumerate() {
        for step in before {
            if *step == "age" {
                sqlx::query(grow).bind(lucia).execute(&mut *c).await?;
                continue;
            }
            if step.ends_with('B') && !with_b {
                continue;
            }
            let fact = if step.ends_with('A') { &a } else { &b };
            let id = fact["id"].as_str().unwrap_or_default();
            if step.starts_with('-') {
                withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
            } else {
                let open = "select id from genome_finding_withdrawal where profile_id = $1 and fact_id = $2";
                let open: Uuid = sqlx::query_scalar(open).bind(lucia).bind(id).fetch_one(&mut *c).await?;
                withdrawal::restore(&mut c, lucia, id, open, None).await?;
            }
        }
        let day = 5 + 7 * n;
        let path = dir.path().join(format!("{day}.vcf"));
        std::fs::write(
            &path,
            format!(
                "##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                 {}\t{}\t900040\t{}\t{}\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
                 CLNSIG={class};GENEINFO=DPYD:1\n",
                site.0, site.1, site.2, site.3
            ),
        )?;
        clinvar::diff_release(&db.pool, &rt.blobs, &path).await?;
        let events = read("/api/profiles/lucia/genome/events").await?;
        let list = events["items"]
            .as_array()
            .or(events["events"].as_array())
            .cloned()
            .unwrap_or_default();
        assert!(events["items"].is_array() || events["events"].is_array(), "{events}");
        let mut history: Vec<Value> = list
            .iter()
            .map(|e| json!([e["release_to"], e["kind"], e["old"]["class"], e["alerted"]]))
            .collect();
        history.sort_by_key(Value::to_string);
        let inbox = read("/api/review?status=open&profile=lucia&kind=genome_reinterpretation").await?;
        let mut alerts: Vec<Value> = inbox["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| json!([i["payload"]["release_to"], i["payload"]["withheld"]]))
            .collect();
        alerts.sort_by_key(Value::to_string);
        let sees = json!({"changes": history, "alerts": alerts, "counted": inbox["open_by_kind"]});
        println!("PROBE | {} | {who} | release {} sees {sees}", plan.name, n + 1);
        seen.push(sees);
        let waiting: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_array(significance, release_date, chrom, pos) from clinvar_withdrawn_baseline",
        )
        .fetch_all(&mut *c)
        .await?;
        println!(
            "PROBE | {} | {who} | release {} waiting {}",
            plan.name,
            n + 1,
            json!(waiting)
        );
    }
    let stored: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_array(e.release_to, e.kind, e.old ->> 'class', e.release_from, e.carrier, e.alerted, \
         (select count(*) from review_item r where r.ref_id = e.id)) from genome_event e order by e.release_to, e.id",
    )
    .fetch_all(&mut *c)
    .await?;
    println!("PROBE | {} | {who} | stored {}", plan.name, json!(stored));
    Ok((seen, json!(stored)))
}

/// The guardian sees the same with and without B, and the person of age has the history an adult would have.
async fn check(plan: usize) -> anyhow::Result<()> {
    let plan = &plans()[plan];
    let both = run(plan, true, false).await?;
    let alone = run(plan, false, false).await?;
    let adult = run(plan, true, true).await?;
    let of_age = plan
        .steps
        .iter()
        .position(|(before, ..)| before.contains(&"age"))
        .unwrap_or_default();
    let guardian = both.0[..of_age] == alone.0[..of_age];
    let last = both.0.last() == adult.0.last();
    println!(
        "VERDICT | {} | the guardian sees the same: {guardian} | of age as an adult: {last}",
        plan.name
    );
    assert!(guardian && last, "{}: guardian {guardian}, of age {last}", plan.name);
    Ok(())
}

#[tokio::test]
async fn case_1() -> anyhow::Result<()> {
    check(0).await
}

#[tokio::test]
async fn case_2() -> anyhow::Result<()> {
    check(1).await
}

#[tokio::test]
async fn case_2_of_age_early() -> anyhow::Result<()> {
    check(2).await
}
