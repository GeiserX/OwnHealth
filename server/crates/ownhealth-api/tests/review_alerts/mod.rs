//! A made-up family with open ClinVar alerts, for the tests of the review list (#602).
#![allow(dead_code)] // each test file uses part of it

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

pub type R = anyhow::Result<()>;

pub struct Env {
    pub db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    pub fam: Family,
    cookie: String,
}

pub async fn env() -> anyhow::Result<Env> {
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
    let secret = sessions::create_session_with(&mut c, fam.user("alex"), None, None, "passkey", Some(false)).await?;
    drop(c);
    let cookie = format!("{}={secret}", sessions::COOKIE);
    let e = Env {
        db,
        _dir: dir,
        rt,
        app,
        fam,
        cookie,
    };
    e.born("lucia", Some(9)).await?;
    Ok(e)
}

impl Env {
    pub async fn get(&self, uri: &str) -> anyhow::Result<Value> {
        let req = Request::get(uri).header("cookie", &self.cookie).body(Body::empty())?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 24).await?)?;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        Ok(body)
    }

    pub async fn born(&self, slug: &str, years_ago: Option<i32>) -> R {
        sqlx::query(
            "update profile set birth_date = (now() - make_interval(years => $2, days => 2))::date where id = $1",
        )
        .bind(self.fam.profile(slug))
        .bind(years_ago)
        .execute(&self.db.pool)
        .await?;
        Ok(())
    }

    /// A genome file of the person. Its document.
    pub async fn file(&self, slug: &str, sample: &str) -> anyhow::Result<Uuid> {
        let mut doc = if slug == "lucia" {
            synthetic::lucia_facts()
        } else {
            synthetic::alex_facts()
        };
        doc["subject"]["sample_id"] = json!(sample);
        let (house, person) = (self.fam.household_id, self.fam.profile(slug));
        let mut c = self.db.pool.acquire().await?;
        let name = format!("{sample}.json");
        Ok(
            synthetic::seed_genome(&mut c, &self.rt.blobs, house, person, &doc, &[], &name, None)
                .await?
                .0,
        )
    }

    /// A ClinVar change of record `n` in a file, on `day` (days after a fixed start).
    pub async fn change(&self, file: Uuid, n: i32, day: f64, sensitive: bool) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id, created_at) \
             select d.profile_id, d.id, 990000 + $2, 'significance_changed', 'TPMT', $4, false, false, '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', '2026-10-12', true, \
             (select f.fact_id from genome_finding f where f.dataset_id = d.id \
             and not (f.sensitive or f.adult_onset or f.carrier) order by f.fact_id limit 1), \
             date_trunc('day', now()) - interval '40 days' + make_interval(secs => 86400 * $3) \
             from genome_dataset d where d.document_id = $1 returning id",
        )
        .bind(file)
        .bind(n)
        .bind(day)
        .bind(sensitive)
        .fetch_one(&self.db.pool)
        .await?)
    }

    /// The open alert of a change, stored on `day`.
    pub async fn alert(&self, event: Uuid, day: f64, withheld: bool) -> anyhow::Result<Uuid> {
        let payload = json!({"event_id": event, "withheld": withheld, "unconfirmed": false, "summary": "made up",
            "summary_en": "made up", "release_from": "2026-10-05", "release_to": "2026-10-12"});
        Ok(sqlx::query_scalar(
            "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, document_id, reasons, \
             payload, created_at) select p.household_id, p.id, 'genome_reinterpretation', 'genome_event', e.id, \
             d.document_id, '{clinvar_change}', $2, \
             date_trunc('day', now()) - interval '40 days' + make_interval(secs => 86400 * $3) \
             from genome_event e join genome_dataset d on d.id = e.dataset_id join profile p on p.id = e.profile_id \
             where e.id = $1 returning id",
        )
        .bind(event)
        .bind(payload)
        .bind(day)
        .fetch_one(&self.db.pool)
        .await?)
    }

    /// Another open item of the person, stored on `day`.
    pub async fn other_item(&self, slug: &str, day: f64) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "insert into review_item (household_id, profile_id, kind, payload, created_at) values ($1, $2, \
             'job_failed', '{\"kind\": \"made-up\"}', \
             date_trunc('day', now()) - interval '40 days' + make_interval(secs => 86400 * $3)) returning id",
        )
        .bind(self.fam.household_id)
        .bind(self.fam.profile(slug))
        .bind(day)
        .fetch_one(&self.db.pool)
        .await?)
    }

    /// Alerts stored in the order 1 to 7 whose changes show in the order 7, 5, 3, 1, 6, 4, 2, with another item after
    /// each day. The alerts as stored, and everything in the order it shows.
    pub async fn moved(&self, slug: &str) -> anyhow::Result<(Vec<Uuid>, Vec<Uuid>)> {
        let (first, second) = (self.file(slug, "FIRST").await?, self.file(slug, "SECOND").await?);
        let mut stored = Vec::new();
        let mut shown = Vec::new();
        for n in 1..=7 {
            let own = self.change(first, n, f64::from(n) / 10.0, true).await?;
            let alert = self.alert(own, f64::from(n) / 10.0, false).await?;
            let day = f64::from(10 + (n * 3) % 7);
            self.change(second, n, day, false).await?;
            stored.push(alert);
            shown.push((day, alert));
            let day = f64::from(9 + n) + 0.5;
            shown.push((day, self.other_item(slug, day).await?));
        }
        shown.sort_by(|a, b| a.0.total_cmp(&b.0));
        Ok((stored, shown.into_iter().map(|(_, id)| id).collect()))
    }

    /// The ids of the list, read in pages of `limit`.
    async fn pages(&self, filter: &str, limit: usize) -> anyhow::Result<Vec<Uuid>> {
        let mut ids = Vec::new();
        loop {
            let uri = format!("/api/review?status=open{filter}&limit={limit}&offset={}", ids.len());
            let page = self.get(&uri).await?;
            let items = page["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return Ok(ids);
            }
            for item in items {
                ids.push(item["id"].as_str().unwrap_or_default().parse()?);
            }
        }
    }

    pub async fn every_page_size(&self, filter: &str, expected: &[Uuid], what: &str) -> R {
        for limit in [1, 2, 3, 5, 100] {
            assert_eq!(self.pages(filter, limit).await?, expected, "{what}: pages of {limit}");
        }
        Ok(())
    }
}
