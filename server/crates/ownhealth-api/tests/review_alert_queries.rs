//! The review list reads the ClinVar alerts of an adult in one go, and every page keeps its order (#602). All data is
//! made up. One test counts database queries through a thread-local tracing subscriber: keep it the only one in this
//! file (`list_records_paging.rs` in ownhealth-mcp says why).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
use tracing_subscriber::layer::{Context, SubscriberExt};
use uuid::Uuid;

type R = anyhow::Result<()>;

#[derive(Clone, Default)]
struct Queries(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Queries {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
    cookie: String,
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
    async fn get(&self, uri: &str) -> anyhow::Result<Value> {
        let req = Request::get(uri).header("cookie", &self.cookie).body(Body::empty())?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 24).await?)?;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        Ok(body)
    }

    /// The number of database queries of one request.
    async fn queries(&self, uri: &str) -> anyhow::Result<usize> {
        let queries = Queries::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(queries.clone()));
        tracing::callsite::rebuild_interest_cache();
        self.get(uri).await?;
        drop(guard);
        let n = queries.0.load(Ordering::Relaxed);
        anyhow::ensure!(n > 0, "{uri}: no query recorded");
        Ok(n)
    }

    async fn born(&self, slug: &str, years_ago: Option<i32>) -> R {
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
    async fn file(&self, slug: &str, sample: &str) -> anyhow::Result<Uuid> {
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
    async fn change(&self, file: Uuid, n: i32, day: f64, sensitive: bool) -> anyhow::Result<Uuid> {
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
    async fn alert(&self, event: Uuid, day: f64, withheld: bool) -> anyhow::Result<Uuid> {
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
    async fn other_item(&self, slug: &str, day: f64) -> anyhow::Result<Uuid> {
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
    async fn moved(&self, slug: &str) -> anyhow::Result<(Vec<Uuid>, Vec<Uuid>)> {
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

    async fn every_page_size(&self, filter: &str, expected: &[Uuid], what: &str) -> R {
        for limit in [1, 2, 3, 5, 100] {
            assert_eq!(self.pages(filter, limit).await?, expected, "{what}: pages of {limit}");
        }
        Ok(())
    }
}

/// The review list, the total in the navigation and the counts per file: 3 or 150 open alerts of an adult cost the
/// same number of queries. The alerts of a minor are still read one by one, which shows that the counter counts.
#[tokio::test]
async fn the_queries_for_an_adult_do_not_grow_with_the_open_alerts() -> R {
    let mut counts = Vec::new();
    for slug in ["alex", "lucia"] {
        let e = env().await?;
        let file = e.file(slug, "ONE").await?;
        let uris = [
            format!("/api/review?limit=1&profile={slug}"),
            "/api/review?limit=1".to_string(),
            format!("/api/review?limit=1&profile={slug}&document_id={file}"),
            "/api/me".to_string(),
            format!("/api/profiles/{slug}/documents"),
        ];
        let mut of_person = Vec::new();
        let mut made = 0;
        for open in [3, 150] {
            for n in made..open {
                let event = e.change(file, n, f64::from(n) / 100.0, false).await?;
                e.alert(event, f64::from(n) / 100.0, n % 3 == 1).await?;
            }
            made = open;
            let mut now = Vec::new();
            for uri in &uris {
                // the first request can write what later ones find, such as the last use of the session
                e.get(uri).await?;
                now.push(e.queries(uri).await?);
            }
            let list = e.get(&uris[0]).await?;
            assert_eq!(
                list["open_by_kind"]["genome_reinterpretation"],
                json!(open),
                "{slug}: {list}"
            );
            of_person.push(now);
        }
        counts.push((uris, of_person));
    }
    let (uris, adult) = &counts[0];
    for (i, uri) in uris.iter().enumerate() {
        assert_eq!(
            adult[0][i], adult[1][i],
            "{uri}: queries with 3 and with 150 open alerts"
        );
    }
    let (uris, minor) = &counts[1];
    for (i, uri) in uris.iter().enumerate() {
        assert!(
            minor[1][i] >= minor[0][i] + 147,
            "{uri}: the counter missed queries: {minor:?}"
        );
    }
    Ok(())
}

/// The order of a minor's list is that of the days it shows, on every page size. It follows the birth date and the
/// household's age of majority as they are at each request: without a birth date, of age, or with a lower age of
/// majority, the alerts stand where they are stored.
#[tokio::test]
async fn a_minor_s_list_keeps_its_order_on_every_page_size() -> R {
    let e = env().await?;
    let (stored, shown) = e.moved("lucia").await?;
    let filter = "&profile=lucia";
    e.every_page_size(filter, &shown, "a minor").await?;
    let others: Vec<Uuid> = shown.iter().copied().filter(|id| !stored.contains(id)).collect();
    let as_stored: Vec<Uuid> = stored.iter().copied().chain(others).collect();

    for (years, what) in [(None, "no birth date"), (Some(18), "of age for two days")] {
        e.born("lucia", years).await?;
        e.every_page_size(filter, &as_stored, what).await?;
    }
    e.born("lucia", Some(17)).await?;
    e.every_page_size(filter, &shown, "seventeen").await?;
    sqlx::query("insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', '16')")
        .bind(e.fam.household_id)
        .execute(&e.db.pool)
        .await?;
    e.every_page_size(filter, &as_stored, "a lower age of majority").await?;
    Ok(())
}

/// One list with the alerts of an adult and of a minor: each stands at the day it shows.
#[tokio::test]
async fn an_adult_and_a_minor_in_one_list_both_keep_their_order() -> R {
    let e = env().await?;
    let (_, shown) = e.moved("lucia").await?;
    let file = e.file("alex", "ADULT").await?;
    let mut expected = Vec::new();
    for (n, pair) in (0..).zip(shown.chunks(2)) {
        let day = f64::from(10 + n) + 0.25;
        let event = e.change(file, 100 + n, day, false).await?;
        expected.extend([pair[0], e.alert(event, day, false).await?, pair[1]]);
    }
    e.every_page_size("", &expected, "both").await
}

/// A person who came of age keeps an alert that tells of another change than its own: it stands at the day of that
/// change, under the file of that change, and counts there.
#[tokio::test]
async fn an_alert_of_a_person_who_came_of_age_stands_at_the_day_it_tells_of() -> R {
    let e = env().await?;
    let (first, second) = (e.file("lucia", "FIRST").await?, e.file("lucia", "SECOND").await?);
    // raised for the guardians of a child: the person reads the other change
    let own = e.change(first, 1, 1.0, false).await?;
    sqlx::query("insert into genome_event_reader (event_id, minor) values ($1, true)")
        .bind(own)
        .execute(&e.db.pool)
        .await?;
    e.change(second, 1, 12.0, false).await?;
    let moved = e.alert(own, 1.0, false).await?;
    let before = e.other_item("lucia", 5.0).await?;
    let plain = e.change(first, 2, 8.0, false).await?;
    let plain = e.alert(plain, 8.0, false).await?;
    let after = e.other_item("lucia", 15.0).await?;
    e.born("lucia", Some(18)).await?;

    let expected = [before, plain, moved, after];
    e.every_page_size("&profile=lucia", &expected, "of age").await?;
    for (file, alert) in [(first, plain), (second, moved)] {
        let filter = format!("&profile=lucia&document_id={file}");
        e.every_page_size(&filter, &[alert], "one file").await?;
    }
    let list = e.get("/api/review?status=open&profile=lucia").await?;
    assert_eq!(list["open_by_kind"]["genome_reinterpretation"], 2, "{list}");
    let files = e.get("/api/profiles/lucia/documents").await?;
    for file in [first, second] {
        let rows = files["items"].as_array().into_iter().flatten();
        let open: Vec<&Value> = rows
            .filter(|f| f["id"] == json!(file))
            .map(|f| &f["open_review"])
            .collect();
        assert_eq!(open, [&json!(1)], "open items of a file: {files}");
    }
    Ok(())
}
