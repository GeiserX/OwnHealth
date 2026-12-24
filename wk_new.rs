#![allow(dead_code, unused_imports)]
//! Scratch only. The last release compares a dataset with one of several files. Then a later version upgrades that
//! database, compares two more releases and answers. All data is synthetic. OH_STAGE: `old`, or the name of the later one.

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
use ownhealth_genome::synthetic::{vrs_id, with_files};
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
const KINDS: [&str; 9] = [
    "published",
    "class first",
    "class second",
    "missing first",
    "missing second",
    "extra first",
    "extra second",
    "moved to first",
    "twice",
];
/// The second finding: none, at the variant of the first one, at its own.
const SECOND: [&str; 3] = ["none", "same variant", "own variant"];

#[derive(Debug, Clone)]
struct Tale {
    was: At,
    next: At,
    plp: bool,
}

fn tales() -> Vec<Tale> {
    let mut out = Vec::new();
    for plp in [false, true] {
        for was in STATES {
            for next in STATES {
                out.push(Tale { was, next, plp });
            }
        }
    }
    out
}

fn place(i: usize, n: usize) -> (&'static str, i64) {
    let step = i64::try_from(i * 30 + n * 10).unwrap_or_default();
    if n > 0 {
        // outside every gene of the carrier and sensitive lists, so that the last release shows a line of the calls
        ("3", 2_000_000 + step)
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

fn second_fact(i: usize, n: usize) -> Value {
    fact(
        if n > 0 { "carrier" } else { "monogenic_pathogenic" },
        "DPYD",
        place(i, n),
    )
}

fn vid(i: usize) -> i64 {
    900_000 + i64::try_from(i).unwrap_or_default()
}

type Row = (usize, i64, &'static str);

/// The published rows of a tale: its record, and one at the second variant that never changes.
fn published(i: usize, at: At) -> Vec<Row> {
    let mut rows = vec![(1, vid(i) + 200_000, PLP)];
    rows.extend(at.map(|(n, class)| (n, vid(i), class)));
    rows
}

/// The rows of a tale in the file that was used.
fn used(i: usize, at: At, kind: usize) -> Vec<Row> {
    let (own, other, extra) = (vid(i), vid(i) + 200_000, vid(i) + 500_000);
    let mut rows = published(i, at);
    match kind {
        1 => rows
            .iter_mut()
            .filter(|r| r.1 == own && r.0 == 0)
            .for_each(|r| r.2 = if r.2 == PLP { VUS } else { PLP }),
        2 => rows.iter_mut().filter(|r| r.1 == other).for_each(|r| r.2 = VUS),
        3 => rows.retain(|r| r.1 != own || r.0 != 0),
        4 => rows.retain(|r| r.1 != other),
        5 => rows.push((0, extra, PLP)),
        6 => rows.push((1, extra, PLP)),
        7 => rows.iter_mut().filter(|r| r.1 == other).for_each(|r| r.0 = 0),
        8 => rows.push((0, other, PLP)),
        _ => {}
    }
    rows
}

fn release(dir: &Path, day: usize, rows: impl Fn(usize) -> Vec<Row>) -> R<PathBuf> {
    let mut lines: Vec<(&str, i64, i64, String)> = Vec::new();
    for i in 0..tales().len() {
        for (n, vid, class) in rows(i) {
            let (chrom, pos) = place(i, n);
            lines.push((
                chrom,
                pos,
                vid,
                format!(
                    "{chrom}\t{pos}\t{vid}\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,\
                     _no_conflicts;CLNSIG={class};GENEINFO=SYNTH{i}:1\n"
                ),
            ));
        }
    }
    lines.sort();
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("r{day:02}.vcf"));
    let head = "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n";
    let body: String = lines.into_iter().map(|l| l.3).collect();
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
    async fn read(&self) -> R<(Got, Value)> {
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
            // an internal id, which no page shows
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
        let mut status = list.clone();
        if let Some(s) = status.as_object_mut() {
            s.shift_remove("events");
        }
        for d in status["datasets"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            for key in ["id", "imported_at", "src"] {
                d.shift_remove(key);
            }
        }
        Ok((out, status))
    }
}

type Got = BTreeMap<i64, [Vec<Value>; 2]>;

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

const WEEKS: usize = 26;
const N: usize = 104;

fn day_of(week: usize) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 4, 6).unwrap_or_default() + chrono::Days::new(7 * week as u64)
}

/// Whether the finding `i` names its ClinVar record.
fn cites(i: usize) -> bool {
    i % 8 == 5
}

/// The class of record `i` in a week, if ClinVar lists it. Four records are new in each week. One in four leaves again
/// after eight weeks, one in four changes its class after five, and two in four stay.
fn class_in(i: usize, week: usize) -> Option<&'static str> {
    let age = week.checked_sub(i % WEEKS)?;
    match (i / WEEKS) % 4 {
        1 if age >= 8 => None,
        2 if age >= 5 => Some(VUS),
        _ => Some(PLP),
    }
}

/// The weekly file. Each fourth record of the raw calls stands where no finding is.
fn file_of(dir: &Path, week: usize) -> R<PathBuf> {
    let mut lines = Vec::new();
    for i in 0..N {
        let Some(class) = class_in(i, week) else { continue };
        let mut add = |n: usize, vid: i64| {
            let (chrom, pos) = place(i, n);
            lines.push((
                chrom,
                pos,
                format!(
                    "{chrom}\t{pos}\t{vid}\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,\
                _no_conflicts;CLNSIG={class};GENEINFO=SYNTH{i}:1\n"
                ),
            ));
        };
        add(0, vid(i));
        if i % 4 == 0 {
            add(1, vid(i) + 200_000);
        }
    }
    lines.sort();
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("w{week:02}.vcf"));
    let body: String = lines.into_iter().map(|l| l.2).collect();
    let date = day_of(week).format("%Y%m%d");
    std::fs::write(
        &path,
        format!("##fileformat=VCFv4.1\n##fileDate={date}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n{body}"),
    )?;
    Ok(path)
}

async fn after(name: &str, calls: bool) -> R {
    let dir = PathBuf::from(format!("{KEEP}/{name}"));
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("kept.json"))?)?;
    let admin = admin_url();
    let url = format!(
        "{}/{name}_new",
        admin.rsplit_once('/').map_or(admin.as_str(), |(b, _)| b)
    );
    let pool = PgPool::connect(&url).await?;
    // what the last release showed the guardian: every line without a flag
    type Line = (String, i64, String, bool);
    let shown: Vec<Line> = sqlx::query_as(
        "select id::text, variation_id, release_to, old ->> 'fact_id' is not null from genome_event \
         where not (sensitive or adult_onset or carrier)",
    )
    .fetch_all(&pool)
    .await?;
    ownhealth_core::migrate::migrate_embedded(&pool).await?;
    pool.close().await;
    let pool = PgPool::connect(&url).await?;
    ownhealth_genome::ingest::recheck_stored_flags(&pool).await?;
    let (app, rt) = app(
        pool.clone(),
        settings(&url, &dir, kept["key"].as_str().unwrap_or_default())?,
        serde_json::from_value(kept["alex"].clone())?,
    )?;
    let last = day_of(WEEKS - 1).to_string();
    let count = |moment: &str, ids: &std::collections::HashSet<String>| {
        type Kind = (&'static str, fn(&Line, &str) -> bool);
        let raw = |l: &Line| l.1 >= vid(0) + 200_000;
        let kinds: [Kind; 5] = [
            ("all", |_, _| true),
            ("names its finding", |l, _| l.3),
            ("the finding names the record", |l, _| {
                !l.3 && cites(usize::try_from(l.1 - vid(0)).unwrap_or_default())
            }),
            ("neither, of the last release", |l, last| {
                !l.3 && !cites(usize::try_from(l.1 - vid(0)).unwrap_or_default()) && l.2 == last
            }),
            ("neither, of an earlier release", |l, last| {
                !l.3 && !cites(usize::try_from(l.1 - vid(0)).unwrap_or_default()) && l.2 != last
            }),
        ];
        for (what, is) in kinds {
            let of: Vec<&Line> = shown.iter().filter(|l| !raw(l) && is(l, &last)).collect();
            let read = of.iter().filter(|l| ids.contains(&l.0)).count();
            println!("WEEKS calls {calls} | {moment} | {what} | {read} of {}", of.len());
        }
        let of: Vec<&Line> = shown.iter().filter(|l| raw(l)).collect();
        let read = of.iter().filter(|l| ids.contains(&l.0)).count();
        println!(
            "WEEKS calls {calls} | {moment} | raw calls alone | {read} of {}",
            of.len()
        );
    };
    count("after the upgrade", &ids(&app).await?);
    let files = dir.join("new");
    synthetic::publish(&file_of(&files, WEEKS - 1)?)?;
    let report = clinvar::diff_release(&pool, &rt.blobs, &file_of(&files, WEEKS)?).await?;
    println!(
        "WEEKS calls {calls} | skipped {:?}",
        report.datasets.iter().map(|d| d.skipped).collect::<Vec<_>>()
    );
    count("after the comparison", &ids(&app).await?);
    pool.close().await;
    Ok(())
}

async fn ids(app: &App) -> R<std::collections::HashSet<String>> {
    let list = app.call("GET", "/api/profiles/lucia/genome/events").await?;
    let events = list["events"].as_array().into_iter().flatten();
    Ok(events.filter_map(|e| e["id"].as_str().map(str::to_string)).collect())
}

#[tokio::test]
async fn weeks() -> R {
    for calls in [false, true] {
        after(&format!("oh_weeks_{calls}"), calls).await?;
    }
    Ok(())
}
