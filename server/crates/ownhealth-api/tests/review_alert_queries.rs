//! The review list reads the ClinVar alerts of an adult in one go (#602). All data is made up. The test counts
//! database queries through a thread-local tracing subscriber: keep it the only one in this file
//! (`list_records_paging.rs` in ownhealth-mcp says why).

mod review_alerts;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use review_alerts::{Env, R, env};
use serde_json::json;
use tracing_subscriber::layer::{Context, SubscriberExt};

#[derive(Clone, Default)]
struct Queries(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Queries {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The number of database queries of one request.
async fn queries(e: &Env, uri: &str) -> anyhow::Result<usize> {
    let queries = Queries::default();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(queries.clone()));
    tracing::callsite::rebuild_interest_cache();
    e.get(uri).await?;
    drop(guard);
    let n = queries.0.load(Ordering::Relaxed);
    anyhow::ensure!(n > 0, "{uri}: no query recorded");
    Ok(n)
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
                now.push(queries(&e, uri).await?);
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
