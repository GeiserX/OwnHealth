//! Scratch only. The same story for two children of whom only one has a hidden finding. The last release lives through
//! it with its own code and answers the guardian; then this version upgrades that database and answers again. All data
//! is synthetic. OH_STAGE is `old` in the last release and `new` in this version.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::config::Settings;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::{TestDb, admin_url, random_secrets_key};
use ownhealth_genome::synthetic::{VcfRow, vrs_id, with_files, write_vcf};
use ownhealth_genome::{clinvar, fact_id, synthetic};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use tower::ServiceExt;
use uuid::Uuid;

type R<T = ()> = anyhow::Result<T>;
const KEEP: &str = "/tmp/oh-keep";
const PLP: &str = "Pathogenic";
const VUS: &str = "Uncertain_significance";
/// Where the record stands: 0 at the finding that shows, 1 at the other called variant.
type At = Option<(usize, &'static str)>;
const STATES: [At; 5] = [None, Some((0, PLP)), Some((0, VUS)), Some((1, PLP)), Some((1, VUS))];
const NEXT: [At; 4] = [Some((0, PLP)), Some((0, VUS)), Some((1, PLP)), None];
const HIDDEN: [&str; 4] = ["none", "at its own variant", "at the other variant", "elsewhere"];

#[derive(Debug, Clone)]
struct Tale {
    past: Vec<At>,
    next: At,
    /// The places other than the one of the finding that shows are on the carrier panel.
    listed: bool,
    dismissed: bool,
}

fn tales(chunk: usize) -> Vec<Tale> {
    let pasts: Vec<Vec<At>> = match chunk {
        0 => STATES.iter().map(|a| vec![*a]).collect(),
        1 => STATES
            .iter()
            .flat_map(|a| STATES.iter().map(|b| vec![*a, *b]))
            .collect(),
        n => STATES
            .iter()
            .flat_map(|b| STATES.iter().map(move |c| vec![STATES[n - 2], *b, *c]))
            .collect(),
    };
    let mut out = Vec::new();
    for past in pasts {
        for next in NEXT {
            for listed in [false, true] {
                for dismissed in [false, true] {
                    out.push(Tale {
                        past: past.clone(),
                        next,
                        listed,
                        dismissed,
                    });
                }
            }
        }
    }
    out
}

/// The place of site `n` (0 shown, 1 the other variant, 2 elsewhere) of tale `i`.
fn place(i: usize, listed: bool, n: usize) -> (&'static str, i64) {
    let step = i64::try_from(i * 30 + n * 10).unwrap_or_default();
    if listed && n > 0 {
        ("1", 97_450_100 + step)
    } else {
        ("3", 1_000_000 + step)
    }
}

fn fact(category: &str, gene: &str, at: (&str, i64)) -> Value {
    let chrom = format!("chr{}", at.0);
    let vrs = vrs_id(&chrom, at.1, "C", "T");
    let key = if category == "pgx" { gene } else { vrs.as_str() };
    let mut fact = json!({
        "id": fact_id(category, gene, key), "category": category, "gene": gene,
        "variants": [{"chrom": chrom, "pos": at.1, "ref": "C", "alt": "T", "vrs_id": vrs,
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

/// On the panel the importer takes a carrier finding. Off it, only the name of a panel gene hides one, from this
/// version on.
fn hidden_fact(i: usize, listed: bool, n: usize) -> Value {
    let category = if listed && n > 0 {
        "carrier"
    } else {
        "monogenic_pathogenic"
    };
    fact(category, "DPYD", place(i, listed, n))
}

fn vid(i: usize) -> i64 {
    900_000 + i64::try_from(i).unwrap_or_default()
}

fn release(dir: &Path, day: usize, rows: &[(usize, bool, At)]) -> R<PathBuf> {
    let mut lines: Vec<(&str, i64, String)> = Vec::new();
    for (i, listed, at) in rows {
        let Some((n, class)) = *at else { continue };
        let (chrom, pos) = place(*i, *listed, n);
        lines.push((
            chrom,
            pos,
            format!(
                "{chrom}\t{pos}\t{}\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
                 CLNSIG={class};GENEINFO=SYNTH{i}:1\n",
                vid(*i)
            ),
        ));
    }
    lines.sort();
    let path = dir.join(format!("r{day:02}.vcf"));
    let head = "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n";
    let body: String = lines.into_iter().map(|l| l.2).collect();
    std::fs::write(
        &path,
        format!("##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n{head}{body}"),
    )?;
    Ok(path)
}

struct App {
    app: Router,
    pool: PgPool,
    alex: Uuid,
}

impl App {
    async fn call(&self, method: &str, uri: &str) -> R<Value> {
        let mut c = self.pool.acquire().await?;
        let secret = sessions::create_session_with(&mut c, self.alex, None, None, "passkey", Some(false)).await?;
        drop(c);
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .body(Body::empty())?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 28).await?;
        anyhow::ensure!(
            status.is_success(),
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&body)
        );
        Ok(serde_json::from_slice(&body)?)
    }

    async fn alerts(&self) -> R<Vec<Value>> {
        let mut all = Vec::new();
        loop {
            let uri = format!(
                "/api/review?status=&profile=lucia&kind=genome_reinterpretation&limit=500&offset={}",
                all.len()
            );
            let page = self.call("GET", &uri).await?;
            let items = page["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return Ok(all);
            }
            all.extend(items);
        }
    }

    /// The record of each change, for the bookkeeping of this test alone.
    async fn records(&self) -> R<HashMap<String, i64>> {
        let rows: Vec<(String, i64)> = sqlx::query_as("select id::text, variation_id from genome_event")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().collect())
    }

    /// What the guardian gets for each record: the lines of the list and the alerts, without row ids and clock times.
    async fn read(&self) -> R<BTreeMap<i64, [Vec<Value>; 2]>> {
        let records = self.records().await?;
        let of = |id: &Value| id.as_str().and_then(|id| records.get(id)).copied();
        let mut out: BTreeMap<i64, [Vec<Value>; 2]> = BTreeMap::new();
        let list = self.call("GET", "/api/profiles/lucia/genome/events").await?;
        for e in list["events"].as_array().into_iter().flatten() {
            let record = of(&e["id"]).ok_or_else(|| anyhow::anyhow!("a line of no change: {e}"))?;
            let mut line = json!({"to": e["release_to"], "from": e["release_from"], "text": e["text"]["en"]});
            for key in ["withheld", "kind", "alerted", "old", "new"] {
                if !e[key].is_null() {
                    line[key] = e[key].clone();
                }
            }
            if let Some(old) = line.get_mut("old").and_then(Value::as_object_mut) {
                old.shift_remove("fact_id");
            }
            out.entry(record).or_default()[0].push(line);
        }
        for a in self.alerts().await? {
            let record = of(&a["payload"]["event_id"]).ok_or_else(|| anyhow::anyhow!("an alert of no change: {a}"))?;
            let mut payload = a["payload"].clone();
            if let Some(p) = payload.as_object_mut() {
                p.shift_remove("event_id");
            }
            out.entry(record).or_default()[1].push(json!({"status": a["status"], "says": payload}));
        }
        for lists in out.values_mut() {
            for list in lists {
                list.sort_by_key(Value::to_string);
            }
        }
        Ok(out)
    }
}

fn settings(url: &str, dir: &Path, key: &str) -> R<Settings> {
    let env: HashMap<String, String> = [
        ("OWNHEALTH_SECRETS_KEY", key.to_string()),
        ("OWNHEALTH_DATABASE_URL", url.to_string()),
        ("OWNHEALTH_DATA_DIR", dir.display().to_string()),
        ("OWNHEALTH_RUN_JOBS", "0".to_string()),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .into();
    Ok(Settings::from(&env)?)
}

fn app(pool: PgPool, settings: Settings, alex: Uuid) -> R<(App, Runtime)> {
    let rt = Runtime::with_pool(settings, pool.clone())?;
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    Ok((App { app, pool, alex }, rt))
}

/// The last release lives through the past of every tale, and its database is kept.
async fn before(name: &str, tales: &[Tale], vcf: bool, plp: bool, hidden: usize) -> R {
    let db = TestDb::new().await?;
    let dir = PathBuf::from(format!("{KEEP}/{name}"));
    std::fs::create_dir_all(&dir)?;
    let key = random_secrets_key();
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let (app, rt) = app(db.pool.clone(), settings(&db.url, &dir, &key)?, fam.user("alex"))?;
    let mut facts = Vec::new();
    let mut calls = Vec::new();
    for (i, t) in tales.iter().enumerate() {
        let category = if plp { "monogenic_pathogenic" } else { "pgx" };
        facts.push(fact(category, &format!("SYNTH{i}"), place(i, t.listed, 0)));
        if hidden > 0 {
            facts.push(hidden_fact(i, t.listed, hidden - 1));
        }
        for n in 0..3 {
            calls.push(place(i, t.listed, n));
        }
    }
    calls.sort_unstable();
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!(facts);
    let mut files = Vec::new();
    if vcf {
        let rows: Vec<VcfRow> = calls
            .iter()
            .map(|(chrom, pos)| VcfRow::new(&format!("chr{chrom}"), *pos, "C", "T", "0/1"))
            .collect();
        files.push(("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &rows, "LR-01")?));
    }
    let (doc, attached) = with_files(&doc, &rt.blobs, BlobOwner::Reference, &files)?;
    let lucia = fam.profile("lucia");
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        lucia,
        &doc,
        &attached,
        "g.json",
        None,
    )
    .await?;
    drop(c);
    let days = tales[0].past.len();
    for day in 0..days {
        let rows: Vec<(usize, bool, At)> = tales
            .iter()
            .enumerate()
            .map(|(i, t)| (i, t.listed, t.past[day]))
            .collect();
        let report = clinvar::diff_release(&db.pool, &rt.blobs, &release(&dir, day + 1, &rows)?).await?;
        anyhow::ensure!(
            report.datasets.len() == 1 && report.datasets[0].skipped.is_none(),
            "{report:?}"
        );
    }
    let records = app.records().await?;
    for a in app.alerts().await? {
        let record = a["payload"]["event_id"].as_str().and_then(|id| records.get(id));
        let i = record.map(|v| v - 900_000).and_then(|i| usize::try_from(i).ok());
        if i.is_some_and(|i| tales[i].dismissed) {
            app.call(
                "POST",
                &format!("/api/review/{}/dismiss", a["id"].as_str().unwrap_or_default()),
            )
            .await?;
        }
    }
    let read = app.read().await?;
    let kept = json!({"key": key, "alex": fam.user("alex"), "read": read.into_iter().collect::<Vec<_>>()});
    std::fs::write(dir.join("kept.json"), kept.to_string())?;
    db.pool.close().await;
    let mut admin = PgConnection::connect(&admin_url()).await?;
    let from = &db.name;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create database \"{name}\" template \"{from}\""
    )))
    .execute(&mut admin)
    .await?;
    Ok(())
}

type Got = BTreeMap<i64, [Vec<Value>; 2]>;

async fn after(_: &str, _: &[Tale], _: usize) -> R<[Got; 2]> {
    anyhow::bail!("this is the last release")
}
fn judge(_: usize, _: &[Tale], _: &[[Got; 2]]) {}

async fn chunk(n: usize) -> R {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let (vcf, plp, old) = (var("OH_VCF") == "1", var("OH_PLP") == "1", var("OH_STAGE") == "old");
    let tales = tales(n);
    let mut got = Vec::new();
    for hidden in 0..HIDDEN.len() {
        let name = format!("oh_keep_{n}_{hidden}");
        if old {
            before(&name, &tales, vcf, plp, hidden).await?;
        } else {
            got.push(after(&name, &tales, hidden).await?);
        }
    }
    if !old {
        judge(n, &tales, &got);
    }
    Ok(())
}

macro_rules! chunks {
    ($($name:ident $n:expr),*) => {$(
        #[tokio::test]
        async fn $name() -> R {
            chunk($n).await
        }
    )*};
}
chunks!(tales_0 0, tales_1 1, tales_2 2, tales_3 3, tales_4 4, tales_5 5, tales_6 6);
