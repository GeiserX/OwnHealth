//! Scratch only. All data is made up.
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{synthetic, withdrawal};
use regex::Regex;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R<T = ()> = anyhow::Result<T>;
const WITHHELD: &str = "A withheld result changed in ClinVar.";
const CHANGED: &str = "A result you carry changed in ClinVar.";

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
}

async fn env() -> anyhow::Result<Env> {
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
    drop(c);
    Ok(Env {
        db,
        _dir: dir,
        rt,
        app,
        fam,
    })
}

impl Env {
    async fn alert(&self, event: Uuid, withheld: bool) -> anyhow::Result<Uuid> {
        let words = if withheld { WITHHELD } else { CHANGED };
        let payload = json!({"event_id": event, "withheld": withheld, "unconfirmed": false, "summary": words,
            "summary_en": words, "release_from": "2026-10-05", "release_to": "2026-10-12"});
        Ok(sqlx::query_scalar(
            "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, document_id, reasons, payload) \
             select p.household_id, e.profile_id, 'genome_reinterpretation', 'genome_event', e.id, d.document_id, \
             '{clinvar_change}', $2 from genome_event e join genome_dataset d on d.id = e.dataset_id \
             join profile p on p.id = e.profile_id where e.id = $1 returning id",
        )
        .bind(event)
        .bind(payload)
        .fetch_one(&self.db.pool)
        .await?)
    }

    async fn app(&self, who: &str, post: Option<Value>, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
        let mut c = self.db.pool.acquire().await?;
        let user = self.fam.user(who);
        let secret = sessions::create_session_with(&mut c, user, None, None, "passkey", Some(false)).await?;
        let (req, body) = match post {
            None => (Request::get(uri), Body::empty()),
            Some(v) => (Request::post(uri), Body::from(v.to_string())),
        };
        let req = req
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 24).await?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    /// The ZIP archive of the person as the guardian gets it: the rows of each file, and what the manifest counts.
    async fn archive(&self, slug: &str) -> anyhow::Result<Vec<(String, Vec<Value>)>> {
        let mut c = self.db.pool.acquire().await?;
        let secret = sessions::create_session(&mut c, self.fam.user("alex"), None, None, "passkey").await?;
        drop(c);
        let req = Request::post(format!("/api/profiles/{slug}/export"))
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"fmt": "zip"}).to_string()))?;
        let res = self.app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        let zip = to_bytes(res.into_body(), 1 << 26).await?;
        let mut out = Vec::new();
        for (name, body) in ownhealth_auth::testing::unzip(&zip)? {
            if name.ends_with(".ndjson") {
                let rows: Result<Vec<Value>, _> = String::from_utf8(body)?.lines().map(serde_json::from_str).collect();
                out.push((name, rows?));
            } else if name == "export-manifest.json" {
                let manifest: Value = serde_json::from_slice(&body)?;
                let said = ["counts", "left_out", "missing_blobs"].map(|k| manifest[k].clone());
                out.push((name, said.to_vec()));
            } else {
                out.push((name, vec![]));
            }
        }
        Ok(out)
    }
}

/// What happens to a child's genome files, by their number.
#[derive(Clone, Copy, Debug)]
enum Do {
    Retract(usize),
    /// The same bytes are uploaded again: the file is active, and its results stay retracted.
    Upload(usize),
    /// A newer file of the same sample.
    Newer(usize),
    /// The person withdraws the result that the change is told of.
    Withdraw,
    /// The guardian decides on the alert.
    Decide(&'static str),
}

/// A child with genome files whose results are the same. A ClinVar change is told in the files of `shows`, the older one
/// first. With `kept_back`, the last file has the same change for a result that is kept back, and `raised` says whether
/// the one alert was raised for that one. Every file is on file in both cases.
struct Files {
    e: Env,
    docs: Vec<Value>,
    /// The id and the name of what a reader can be told of.
    names: Vec<(String, String)>,
    /// The times that a reader can be told, and what they are of.
    times: Vec<(chrono::DateTime<chrono::Utc>, String)>,
    files: Vec<Uuid>,
}

impl Files {
    async fn new(shows: usize, kept_back: Option<bool>) -> anyhow::Result<Files> {
        let e = env().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        let mut f = Files {
            docs: Vec::new(),
            names: vec![(e.fam.user("alex").to_string(), "alex".into())],
            times: Vec::new(),
            files: Vec::new(),
            e,
        };
        let raised_for = if kept_back == Some(true) { shows } else { 0 };
        for n in 0..=shows {
            let mut doc = synthetic::lucia_facts();
            doc["subject"]["sample_id"] = json!(format!("FILE{n}"));
            let mut c = f.e.db.pool.acquire().await?;
            let name = format!("{n}.json");
            let (file, _) = synthetic::seed_genome(&mut c, &f.e.rt.blobs, house, lucia, &doc, &[], &name, None).await?;
            f.docs.push(doc);
            f.files.push(file);
            f.names.push((file.to_string(), format!("file {n}")));
            if n == shows && kept_back.is_none() {
                continue;
            }
            // the change that the alert was raised for is the oldest one
            let hours = if n == raised_for { 9 } else { 8 - i32::try_from(n)? };
            let (event, at): (Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
                "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
                 carrier, old, new, release_from, release_to, alerted, fact_id, created_at) select d.profile_id, d.id, \
                 999001, 'significance_changed', 'TPMT', false, false, $2, '{}', '{\"class\": \"plp\", \"stars\": 2}', \
                 '2026-10-05', '2026-10-12', true, (select f.fact_id from genome_finding f where f.dataset_id = d.id \
                 and f.gene = 'TPMT' limit 1), now() - make_interval(hours => $3) from genome_dataset d \
                 where d.document_id = $1 returning id, created_at",
            )
            .bind(file)
            .bind(n == shows)
            .bind(hours)
            .fetch_one(&mut *c)
            .await?;
            f.names.push((event.to_string(), format!("change {n}")));
            f.times.push((at, format!("the day of change {n}")));
            drop(c);
            if n == raised_for {
                let alert = f.e.alert(event, n == shows).await?;
                f.names.push((alert.to_string(), "alert".into()));
            }
        }
        sqlx::query("update review_item r set created_at = g.created_at from genome_event g where g.id = r.ref_id")
            .execute(&f.e.db.pool)
            .await?;
        Ok(f)
    }

    fn alert(&self) -> &str {
        self.names.iter().find(|n| n.1 == "alert").map_or("", |n| n.0.as_str())
    }

    async fn step(&mut self, step: Do) -> R {
        let lucia = self.e.fam.profile("lucia");
        match step {
            Do::Retract(n) => {
                let uri = format!("/api/documents/{}/retract", self.files[n]);
                let (status, said) = self.e.app("alex", Some(json!({"reason": "made up"})), &uri).await?;
                assert_eq!(status, StatusCode::OK, "{said}");
                let at = sqlx::query_scalar(
                    "select ts from audit_event where tool = 'POST /api/documents/{id}/retract' \
                     order by id desc limit 1",
                )
                .fetch_one(&self.e.db.pool)
                .await?;
                self.times.push((at, format!("when file {n} was retracted")));
            }
            Do::Upload(n) => {
                let mut c = self.e.db.pool.acquire().await?;
                let (house, name) = (self.e.fam.household_id, format!("{n}.json"));
                let blobs = &self.e.rt.blobs;
                let (file, _) =
                    synthetic::seed_genome(&mut c, blobs, house, lucia, &self.docs[n], &[], &name, None).await?;
                assert_eq!(file, self.files[n]);
                let active: bool = sqlx::query_scalar("select status = 'active' from document where id = $1")
                    .bind(file)
                    .fetch_one(&mut *c)
                    .await?;
                assert!(active, "the file is back");
            }
            Do::Newer(n) => {
                let mut doc = self.docs[n].clone();
                doc["provenance"]["generated_utc"] = json!("2026-10-20T00:00:00Z");
                let mut c = self.e.db.pool.acquire().await?;
                let (house, name) = (self.e.fam.household_id, format!("newer {n}.json"));
                let blobs = &self.e.rt.blobs;
                let (file, _) = synthetic::seed_genome(&mut c, blobs, house, lucia, &doc, &[], &name, None).await?;
                assert_ne!(file, self.files[n]);
                self.names.push((file.to_string(), format!("newer file {n}")));
                let left: String = sqlx::query_scalar("select status from genome_dataset where document_id = $1")
                    .bind(self.files[n])
                    .fetch_one(&mut *c)
                    .await?;
                assert_eq!(left, "superseded");
            }
            Do::Withdraw => {
                let mut c = self.e.db.pool.acquire().await?;
                let id = self.docs[0]["facts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|f| f["gene"] == "TPMT");
                let id = id.and_then(|f| f["id"].as_str()).unwrap_or_default();
                withdrawal::withdraw(&mut c, lucia, id, "a made-up reason", None).await?;
            }
            Do::Decide(what) => {
                let uri = format!("/api/review/{}/{what}", self.alert());
                let (status, said) = self.e.app("alex", Some(json!({"reason": "by hand"})), &uri).await?;
                assert_eq!(status, StatusCode::OK, "{said}");
            }
        }
        Ok(())
    }

    /// `v` with a name in place of each id and time that is known. What is not known reads as `id` and `time`.
    fn named(&self, v: &Value) -> anyhow::Result<Value> {
        let mut text = v.to_string();
        for (id, name) in &self.names {
            text = text.replace(id, name);
        }
        let time = Regex::new("[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]{8,}(Z|[+-][0-9:]{5})")?;
        let text = time.replace_all(&text, |at: &regex::Captures<'_>| {
            let at = chrono::DateTime::parse_from_rfc3339(&at[0]).ok();
            let known = self.times.iter().find(|(t, _)| at.is_some_and(|at| at == *t));
            known.map_or("time", |(_, name)| name).to_string()
        });
        let id = Regex::new("[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9a-f]{64}|src_[0-9a-z_]+")?;
        Ok(serde_json::from_str(&id.replace_all(&text, "id"))?)
    }

    /// The alerts in one inbox as (status, file, change, why): what a guardian or a person of age reads first.
    async fn inbox(&self, status: &str) -> anyhow::Result<Vec<String>> {
        let uri = format!("/api/review?status={status}&profile=lucia&kind=genome_reinterpretation");
        let (code, list) = self.e.app("alex", None, &uri).await?;
        assert_eq!(code, StatusCode::OK, "{list}");
        let list = self.named(&list)?;
        let text = |v: &Value| v.as_str().unwrap_or("-").to_string();
        let line = |i: &Value| {
            let words = if i["payload"]["withheld"] == true {
                "withheld, "
            } else {
                ""
            };
            format!(
                "{} {}: {words}{}",
                text(&i["status"]),
                text(&i["document_id"]),
                text(&i["decision_reason"])
            )
        };
        Ok(list["items"].as_array().into_iter().flatten().map(line).collect())
    }

    /// The changes on the page and those in the archive.
    async fn lines(&self) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let ids = |rows: Option<&Vec<Value>>| -> Vec<String> {
            let ids = rows.into_iter().flatten().filter_map(|r| r["id"].as_str());
            ids.map(String::from).collect()
        };
        let (status, page) = self.e.app("alex", None, "/api/profiles/lucia/genome/events").await?;
        assert_eq!(status, StatusCode::OK, "{page}");
        let page = ids(self.named(&page)?["events"].as_array());
        let mut kept = Vec::new();
        for (file, rows) in self.e.archive("lucia").await? {
            if file.contains("genome_event.") {
                kept = ids(self.named(&json!(rows))?.as_array());
            }
        }
        Ok((page, kept))
    }
}

/// The files, what happens to them, and the alert that the guardians read then.
type Story = (&'static str, usize, &'static [Do], &'static [&'static str]);

const STORIES: [Story; 13] = [
    (
        "the file is retracted",
        1,
        &[Do::Retract(0)],
        &["dismissed file 0: document retracted"],
    ),
    (
        "the file, then the other one",
        1,
        &[Do::Retract(0), Do::Retract(1)],
        &["dismissed file 0: document retracted"],
    ),
    (
        "the other one, then the file",
        1,
        &[Do::Retract(1), Do::Retract(0)],
        &["dismissed file 0: document retracted"],
    ),
    (
        "the file comes back",
        1,
        &[Do::Retract(0), Do::Upload(0)],
        &["dismissed file 0: document retracted"],
    ),
    ("withdrawn before", 1, &[Do::Withdraw, Do::Retract(0)], &[]),
    (
        "dismissed by hand before",
        1,
        &[Do::Decide("dismiss"), Do::Retract(0)],
        &["dismissed file 0: by hand"],
    ),
    (
        "rejected by hand before",
        1,
        &[Do::Decide("reject"), Do::Retract(0)],
        &["rejected file 0: by hand"],
    ),
    ("a newer file of the sample", 1, &[Do::Newer(0)], &["open file 0: -"]),
    (
        "a newer file, then the old one goes",
        1,
        &[Do::Newer(0), Do::Retract(0)],
        &["dismissed file 0: document retracted"],
    ),
    (
        "a newer file, then the other one goes",
        1,
        &[Do::Newer(0), Do::Retract(1)],
        &["open file 0: -"],
    ),
    (
        "a newer file, the old one goes and comes back",
        1,
        &[Do::Newer(0), Do::Retract(0), Do::Upload(0)],
        &["dismissed file 0: document retracted"],
    ),
    ("another file shows it too", 2, &[Do::Retract(0)], &["open file 1: -"]),
    (
        "both files that show it",
        2,
        &[Do::Retract(0), Do::Retract(1)],
        &["dismissed file 1: document retracted"],
    ),
];

#[tokio::test]
async fn zz_after_a_retraction() -> R {
    for grown in [false, true] {
        for (what, shows, steps, _) in STORIES {
            for kept_back in [None, Some(false), Some(true)] {
                let mut f = Files::new(shows, kept_back).await?;
                if grown {
                    sqlx::query("update profile set birth_date = '1980-01-01' where id = $1")
                        .bind(f.e.fam.profile("lucia"))
                        .execute(&f.e.db.pool)
                        .await?;
                }
                let mut said = String::new();
                for step in steps {
                    if let Err(e) = f.step(*step).await {
                        said = format!("step failed {e}");
                    }
                }
                let mut inbox = Vec::new();
                for status in ["open", "dismissed", "rejected"] {
                    inbox.extend(f.inbox(status).await?);
                }
                let (page, archive) = f.lines().await?;
                println!(
                    "AFTER of age {grown} | {what} | {kept_back:?} | {inbox:?} | page {page:?} | archive {archive:?} {said}"
                );
            }
        }
    }
    Ok(())
}
