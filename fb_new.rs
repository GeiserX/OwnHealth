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

/// The last release compares with the file of `kind`, and its database is kept.
async fn before(name: &str, kind: usize, second: usize) -> R {
    let db = TestDb::new().await?;
    let dir = PathBuf::from(format!("{KEEP}/{name}"));
    std::fs::create_dir_all(&dir)?;
    let key = random_secrets_key();
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let (_, rt) = app(db.pool.clone(), settings(&db.url, &dir, &key)?, fam.user("alex"))?;
    let tales = tales();
    let mut facts = Vec::new();
    for (i, t) in tales.iter().enumerate() {
        let category = if t.plp { "monogenic_pathogenic" } else { "pgx" };
        facts.push(fact(category, &format!("SYNTH{i}"), place(i, 0)));
        if second > 0 {
            facts.push(second_fact(i, second - 1));
        }
    }
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!(facts);
    let mut files = Vec::new();
    if std::env::var("OH_CALLS").is_ok() {
        let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
        let mut rows = Vec::new();
        for n in [1, 0] {
            for i in 0..tales.len() {
                let (chrom, pos) = place(i, n);
                rows.push(synthetic::VcfRow::new(&format!("chr{chrom}"), pos, "C", "T", "0/1"));
            }
        }
        files.push((
            "calls_vcf".to_string(),
            synthetic::write_vcf(&format!("{sample}.vcf.gz"), &rows, &sample)?,
        ));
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
    let file = release(&dir.join("old"), 1, |i| used(i, tales[i].was, kind))?;
    let report = clinvar::diff_release(&db.pool, &rt.blobs, &file).await?;
    anyhow::ensure!(
        report.datasets.len() == 1 && report.datasets[0].skipped.is_none(),
        "{report:?}"
    );
    let kept = json!({"key": key, "alex": fam.user("alex"), "lucia": lucia, "household": fam.household_id});
    std::fs::write(dir.join("kept.json"), kept.to_string())?;
    db.pool.close().await;
    let mut admin = PgConnection::connect(&admin_url()).await?;
    let from = &db.name;
    for stage in ["main", "new"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "create database \"{name}_{stage}\" template \"{from}\""
        )))
        .execute(&mut admin)
        .await?;
    }
    Ok(())
}

async fn after(name: &str, stage: &str, kind: usize, second: usize) -> R {
    let dir = PathBuf::from(format!("{KEEP}/{name}"));
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("kept.json"))?)?;
    let admin = admin_url();
    let url = format!(
        "{}/{name}_{stage}",
        admin.rsplit_once('/').map_or(admin.as_str(), |(b, _)| b)
    );
    let pool = PgPool::connect(&url).await?;
    let applied = ownhealth_core::migrate::migrate_embedded(&pool).await?;
    anyhow::ensure!(!applied.is_empty(), "nothing was migrated");
    pool.close().await;
    let pool = PgPool::connect(&url).await?;
    ownhealth_genome::ingest::recheck_stored_flags(&pool).await?;
    let alex: Uuid = serde_json::from_value(kept["alex"].clone())?;
    let (app, rt) = app(
        pool.clone(),
        settings(&url, &dir, kept["key"].as_str().unwrap_or_default())?,
        alex,
    )?;
    let tales = tales();
    // what the guardian gets after the upgrade, before any comparison
    for (vid, lists) in app.read().await?.0 {
        println!(
            "EARLY {stage} | {} | {} | {vid} | {} | {}",
            KINDS[kind],
            SECOND[second],
            lists[0].len(),
            lists[1].len()
        );
    }
    let files = dir.join(stage);
    let first = release(&files, 1, |i| published(i, tales[i].was))?;
    synthetic::publish(&first)?;
    anyhow::ensure!(first.exists());
    for day in [2, 3] {
        let file = release(&files, day, |i| published(i, tales[i].next))?;
        let report = clinvar::diff_release(&pool, &rt.blobs, &file).await?;
        anyhow::ensure!(
            report.datasets.len() == 1
                && report.datasets[0]
                    .skipped
                    .is_none_or(|w| w == "waiting_for_older_release"),
            "{report:?}"
        );
        if let Some(why) = report.datasets[0].skipped {
            println!("WAITS {stage} | {} | {} | {day} | {why}", KINDS[kind], SECOND[second]);
        }
    }
    let (got, status) = app.read().await?;
    println!("STATUS {stage} | {} | {} | {status}", KINDS[kind], SECOND[second]);
    let short = |c: &Value| format!("{}{}", c["class"].as_str().unwrap_or("-"), c["stars"]);
    for (i, t) in tales.iter().enumerate() {
        let mut said = Vec::new();
        for (what, vid) in [
            ("own", vid(i)),
            ("other", vid(i) + 200_000),
            ("extra", vid(i) + 500_000),
        ] {
            let Some([lines, alerts]) = got.get(&vid) else { continue };
            for l in lines {
                said.push(match l.get("withheld") {
                    Some(w) => format!("{what} {} withheld {w}", l["to"]),
                    None => format!(
                        "{what} {} {} {}>{} from {} alert {}",
                        l["to"],
                        l["kind"],
                        short(&l["old"]),
                        short(&l["new"]),
                        l["from"],
                        l["alerted"]
                    ),
                });
            }
            for a in alerts {
                said.push(format!(
                    "{what} ALERT {} {} withheld {}",
                    a["says"]["release_to"], a["status"], a["says"]["withheld"]
                ));
            }
        }
        println!(
            "ROW {stage} | {} | {} | {i} | {:?} | {:?} | {} | {}",
            KINDS[kind],
            SECOND[second],
            t.was,
            t.next,
            t.plp,
            said.join("; ").replace('"', "")
        );
    }
    exported(&pool, &rt, &kept, KINDS[kind], SECOND[second]).await?;
    if stage == "new" {
        later(&app, &rt, &kept, (kind, second), &files, &got).await?;
    }
    pool.close().await;
    Ok(())
}

/// More releases with the same classes, also after every alert is dismissed: nothing is told again. Then the class
/// that the page and the agent tool give for each finding. Last, a release that changes classes has to be told.
async fn later(app: &App, rt: &Runtime, kept: &Value, (kind, second): (usize, usize), files: &Path, got: &Got) -> R {
    let tales = tales();
    let who = format!("{} | {}", KINDS[kind], SECOND[second]);
    let lucia: Uuid = serde_json::from_value(kept["lucia"].clone())?;
    for i in 0..tales.len() {
        println!("TEXT {who} | {i} | {}", json!(got.get(&vid(i))));
    }
    let mut waits = 0;
    for day in [4, 5, 6] {
        if day == 5 {
            sqlx::query("update review_item set status = 'dismissed', decided_at = now() where kind = 'genome_reinterpretation'")
                .execute(&app.pool)
                .await?;
        }
        let file = release(files, day, |i| published(i, tales[i].next))?;
        let report = clinvar::diff_release(&app.pool, &rt.blobs, &file).await?;
        waits += usize::from(report.datasets[0].skipped.is_some());
        let mut now = app.read().await?.0;
        if day > 4 {
            for [_, alerts] in now.values_mut() {
                for a in alerts {
                    anyhow::ensure!(a["status"] == "dismissed", "{who}, day {day}: raised again: {a}");
                    a["status"] = json!("open");
                }
            }
        }
        anyhow::ensure!(now == *got, "{who}, day {day}: told again");
    }
    println!(
        "AGAIN {who} | the same after 3 more releases | records {} | waits {waits}",
        got.len()
    );
    let page = app.call("GET", "/api/profiles/lucia/genome").await?;
    let of = |all: &Value, i: usize| -> Vec<Value> {
        let gene = json!(format!("SYNTH{i}"));
        let all = all.as_array().into_iter().flatten();
        all.filter(|f| f["gene"] == gene).cloned().collect()
    };
    let shown: Vec<Vec<Value>> = (0..tales.len()).map(|i| of(&page["findings"], i)).collect();
    // the agent tool gives the class now for a finding that names its record: only from here on they do
    sqlx::raw_sql(
        "begin; set local session_replication_role = replica; update genome_finding set \
         fact = jsonb_set(fact, '{variants,0,clinvar_variation_id}', to_jsonb(900000 + substr(gene, 6)::bigint)), \
         clinvar_variation_id = 900000 + substr(gene, 6)::bigint where gene like 'SYNTH%'; commit",
    )
    .execute(&app.pool)
    .await?;
    let mut c = app.pool.acquire().await?;
    let gate = ownhealth_genome::Gate::new(false, true);
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap_or_default();
    let mut found =
        ownhealth_genome::list_findings(&mut c, lucia, &gate, &ownhealth_genome::FindingsQuery::default()).await?;
    clinvar::attach_now(&mut c, lucia, day, &gate, &mut found).await?;
    drop(c);
    for (i, page) in shown.iter().enumerate() {
        let mut page = json!(page);
        for f in page
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            f.shift_remove("src");
        }
        let now: Vec<Value> = of(&found["findings"], i)
            .iter()
            .map(|f| f["clinvar_now"].clone())
            .collect();
        println!("NOW {who} | {i} | {} | {page}", json!(now));
    }
    // the findings as they were, so that the last release meets the same data
    sqlx::raw_sql(
        "begin; set local session_replication_role = replica; update genome_finding set \
         fact = fact #- '{variants,0,clinvar_variation_id}', clinvar_variation_id = null \
         where gene like 'SYNTH%'; commit",
    )
    .execute(&app.pool)
    .await?;
    anyhow::ensure!(
        app.read().await?.0.len() == got.len(),
        "{who}: the findings are not as they were"
    );
    let file = release(files, 7, |i| {
        let turned = tales[i]
            .next
            .map(|(n, class)| (n, if class == PLP { VUS } else { PLP }));
        published(i, turned)
    })?;
    let last = clinvar::diff_release(&app.pool, &rt.blobs, &file).await?;
    anyhow::ensure!(last.datasets[0].skipped.is_some() == (waits == 3), "{who}: {last:?}");
    let mut after = app.read().await?.0;
    // the alerts dismissed above are no news
    for [_, alerts] in after.values_mut() {
        for a in alerts {
            a["status"] = json!("open");
        }
    }
    let told = after.iter().filter(|(vid, lists)| got.get(vid) != Some(lists)).count();
    println!("CONTROL {who} | records with news after a release that turns the classes | {told} | waits {waits}");
    Ok(())
}

/// The lines of the guardian's archive that tell of ClinVar, without ids, clock times and digests.
async fn exported(pool: &PgPool, rt: &Runtime, kept: &Value, kind: &str, second: &str) -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    use std::io::Read;
    let id = |k: &str| serde_json::from_value::<Uuid>(kept[k].clone());
    let mut c = pool.acquire().await?;
    let reader = Principal::session(id("alex")?, id("household")?);
    let reach = ExportReach::of(&effective_permission(&mut c, &reader, id("lucia")?).await?);
    let mut out = std::io::Cursor::new(Vec::new());
    export_profile_for(&mut c, &rt.blobs, id("lucia")?, &mut out, "zip", reach).await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(out.into_inner()))?;
    let ids = regex::Regex::new(r"src_[0-9a-z_]+|[0-9a-f]{8}-[0-9a-f-]{27}|\d{4}-\d\d-\d\dT[0-9:.]+(Z|[+-]\d\d:\d\d)")?;
    let mut all = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name()?.into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let Ok(text) = String::from_utf8(bytes) else { continue };
        for line in text.lines().filter(|l| l.contains("release") || l.contains("clinvar")) {
            let Ok(mut row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            // digests and sizes of the genome file itself are another matter
            if let Some(row) = row.as_object_mut() {
                row.retain(|k, _| !k.contains("blob") && !k.contains("sha256") && !k.contains("size"));
            }
            all.push(format!("{name} {}", ids.replace_all(&row.to_string(), "<>")));
        }
    }
    all.sort();
    let digest = <sha2::Sha256 as sha2::Digest>::digest(all.join("\n").as_bytes());
    println!(
        "EXPORT {kind} | {second} | {} lines | {}",
        all.len(),
        digest.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    std::fs::write(format!("{KEEP}/export {kind} {second}"), all.join("\n"))?;
    Ok(())
}

async fn part(second: usize) -> R {
    let stage = std::env::var("OH_STAGE").unwrap_or_default();
    for kind in 0..KINDS.len() {
        let name = format!("oh_kinds_{kind}_{second}");
        if stage == "old" {
            before(&name, kind, second).await?;
        } else {
            after(&name, &stage, kind, second).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn second_none() -> R {
    part(0).await
}

#[tokio::test]
async fn second_same_variant() -> R {
    part(1).await
}

#[tokio::test]
async fn second_own_variant() -> R {
    part(2).await
}
