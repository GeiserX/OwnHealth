//! Scratch only. All data is made up.
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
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
}
/// Scratch: what the inbox says after one of two genome files is retracted. Made-up values.
async fn after_retraction(second: bool, raised_for_second: bool, grown: bool) -> anyhow::Result<String> {
    let e = env().await?;
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    let mut files = Vec::new();
    for n in 0..=usize::from(second) {
        let mut doc = synthetic::lucia_facts();
        doc["subject"]["sample_id"] = json!(format!("FILE{n}"));
        let mut c = e.db.pool.acquire().await?;
        let name = format!("{n}.json");
        let (file, _) = synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], &name, None).await?;
        drop(c);
        let event: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier, \
             old, new, release_from, release_to, alerted, fact_id) select d.profile_id, d.id, 999001, \
             'significance_changed', 'TPMT', false, false, $2, '{}', '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', \
             '2026-10-12', true, (select f.fact_id from genome_finding f where f.dataset_id = d.id and f.gene = 'TPMT' \
             limit 1) from genome_dataset d where d.document_id = $1 returning id",
        )
        .bind(file)
        .bind(n == 1)
        .fetch_one(&e.db.pool)
        .await?;
        files.push((file, event));
    }
    let raised = usize::from(raised_for_second);
    e.alert(files[raised].1, raised_for_second).await?;
    if grown {
        sqlx::query("update profile set birth_date = '1980-01-01' where id = $1")
            .bind(lucia)
            .execute(&e.db.pool)
            .await?;
    }
    let list = async |status: &str| -> anyhow::Result<Vec<String>> {
        let uri = format!("/api/review?status={status}&profile=lucia&kind=genome_reinterpretation");
        let (_, list) = e.app("alex", None, &uri).await?;
        let items = list["items"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
            .map(|i| {
                let first = i["document_id"] == json!(files[0].0);
                format!(
                    "{} withheld {} first file {first}",
                    i["status"], i["payload"]["withheld"]
                )
            })
            .collect())
    };
    let before = list("open").await?;
    let why = json!({"reason": "a made-up reason"});
    let uri = format!("/api/documents/{}/retract", files[0].0);
    let (status, said) = e.app("alex", Some(why), &uri).await?;
    assert_eq!(status, StatusCode::OK, "{said}");
    let out = format!(
        "before {before:?} | open {:?} | dismissed {:?}",
        list("open").await?,
        list("dismissed").await?
    );
    let stored: Vec<(String, bool)> = sqlx::query_as(
        "select status, document_id = $1 from review_item where kind = 'genome_reinterpretation' order by 1",
    )
    .bind(files[0].0)
    .fetch_all(&e.db.pool)
    .await?;
    let findings: Vec<(String, i64)> =
        sqlx::query_as("select status, count(*) from genome_finding where gene = 'TPMT' group by 1 order by 1")
            .fetch_all(&e.db.pool)
            .await?;
    Ok(format!("{out} | stored {stored:?} | findings {findings:?}"))
}

#[tokio::test]
async fn zz_after_a_retraction() -> R {
    for grown in [false, true] {
        for (what, second, raised) in [
            ("one file", false, false),
            ("two, raised for the first", true, false),
            ("two, raised for the second", true, true),
        ] {
            println!(
                "AFTER of age {grown} | {what} | {}",
                after_retraction(second, raised, grown).await?
            );
        }
    }
    Ok(())
}
