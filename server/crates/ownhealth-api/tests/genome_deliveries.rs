//! REST: genome deliveries. Only the owner imports, after a fresh sign-in; the list applies the
//! reader's gate; no answer carries a file's path. All data is synthetic.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ownhealth_api::routes::genome::deliveries;
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, PrincipalKind, scope_set};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

type R = anyhow::Result<()>;

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

const BAM: &[u8] = b"synthetic alignment bytes";

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    lab: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
}

async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let lab = tempfile::tempdir()?;
    std::fs::create_dir_all(lab.path().join("run1"))?;
    std::fs::write(lab.path().join("run1/sample.bam"), BAM)?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = false;
    settings.genome_roots = vec![("lab".into(), lab.path().to_path_buf())];
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    drop(c);
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    Ok(Env {
        db,
        _dir: dir,
        lab,
        rt,
        app,
        fam,
    })
}

fn manifest() -> Value {
    json!({
        "schema": "ownhealth.genome-delivery/v1",
        "subject": {"sample_id": "LN-SAMPLE-7"},
        "delivery": {"supplier": "LabNorte", "assay": "wgs", "build": "GRCh38", "received_on": "2026-03-14"},
        "files": [
            {"key": "bam", "role": "alignment", "size": BAM.len(), "sha256": sha_hex(BAM),
             "location": {"root": "lab", "path": "run1/sample.bam"}},
            {"key": "reads", "role": "raw_reads"},
            {"key": "report", "role": "report", "label": "Carrier report"}
        ]
    })
}

impl Env {
    async fn send(
        &self,
        slug: &str,
        fresh: bool,
        req: axum::http::request::Builder,
        body: Body,
    ) -> anyhow::Result<(StatusCode, Value)> {
        let mut c = self.db.pool.acquire().await?;
        let secret =
            sessions::create_session_with(&mut c, self.fam.user(slug), None, None, "passkey", Some(fresh)).await?;
        let req = req
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .body(body)?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 24).await?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    async fn get(&self, slug: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
        self.send(slug, false, Request::get(uri), Body::empty()).await
    }

    async fn post(&self, slug: &str, fresh: bool, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
        let req = Request::post(uri).header("content-type", "application/json");
        self.send(slug, fresh, req, Body::from(body.to_string())).await
    }

    fn token(&self, scopes: &[&str]) -> Principal {
        let mut p = Principal::session(self.fam.user("alex"), self.fam.household_id);
        p.kind = PrincipalKind::Token;
        p.scopes = scope_set(scopes);
        p.token_label = Some("test agent".into());
        p
    }

    fn assert_no_path(&self, body: &Value) {
        let text = body.to_string();
        assert!(!text.contains("run1/sample.bam"), "path in {text}");
        assert!(
            !text.contains(&self.lab.path().display().to_string()),
            "root path in {text}"
        );
        assert!(!text.contains("location_ref"), "{text}");
    }
}

fn code(body: &Value) -> &Value {
    &body["detail"]["code"]
}

#[tokio::test]
async fn the_owner_reviews_and_imports_after_a_fresh_sign_in() -> R {
    let e = env().await?;
    let body = json!({"manifest": manifest().to_string()});
    let (status, out) = e
        .post(
            "alex",
            false,
            "/api/profiles/alex/genome/deliveries/review",
            body.clone(),
        )
        .await?;
    assert_eq!(
        (status, code(&out)),
        (StatusCode::FORBIDDEN, &json!("step_up_required")),
        "{out}"
    );

    let (status, review) = e
        .post(
            "alex",
            true,
            "/api/profiles/alex/genome/deliveries/review",
            body.clone(),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["profile"]["display_name"], "Alex Rivera");
    assert_eq!(review["delivery"]["sample_id"], "LN-SAMPLE-7");
    assert_eq!(review["files"][0]["storage"], "reference");
    assert_eq!(review["files"][0]["root"], "lab");
    assert_eq!(review["files"][0]["found"], true);
    assert_eq!(review["files"][1]["storage"], "unavailable");
    e.assert_no_path(&review);

    // a viewer of the profile never records deliveries, even freshly signed in
    let (status, _) = e
        .post("sam", true, "/api/profiles/alex/genome/deliveries/review", body.clone())
        .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, out) = e
        .post("alex", true, "/api/profiles/alex/genome/deliveries", body.clone())
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let id = out["id"].as_str().unwrap_or_default().to_string();
    let (status, again) = e
        .post("alex", true, "/api/profiles/alex/genome/deliveries", body)
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{again}");

    let (status, list) = e.get("alex", "/api/profiles/alex/genome/deliveries").await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["can_manage"], true);
    assert_eq!(list["roots"], json!(["lab"]));
    let d = &list["deliveries"][0];
    assert_eq!(d["id"], id.as_str());
    assert_eq!(d["received_on"], "2026-03-14");
    // the report waits for the sensitive switch, as findings do
    let roles: Vec<&str> = d["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["role"].as_str())
        .collect();
    assert_eq!(roles, ["raw_reads", "alignment"]);
    assert_eq!(list["withheld"]["sensitive"], 1);
    assert_eq!(d["assets"][1]["root"], "lab");
    assert_eq!(d["assets"][1]["checking"], true);
    e.assert_no_path(&list);

    let (status, out) = e
        .post(
            "alex",
            false,
            &format!("/api/profiles/alex/genome/deliveries/{id}/verify"),
            json!({}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["files"], 1);

    let (status, _) = e
        .post(
            "alex",
            true,
            &format!("/api/profiles/alex/genome/deliveries/{id}/retract"),
            json!({}),
        )
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, out) = e
        .post(
            "alex",
            false,
            &format!("/api/profiles/alex/genome/deliveries/{id}/retract"),
            json!({"reason": "wrong sample"}),
        )
        .await?;
    assert_eq!(
        (status, code(&out)),
        (StatusCode::FORBIDDEN, &json!("step_up_required"))
    );
    let (status, _) = e
        .post(
            "alex",
            true,
            &format!("/api/profiles/alex/genome/deliveries/{id}/retract"),
            json!({"reason": "wrong sample"}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = e.get("alex", "/api/profiles/alex/genome/deliveries").await?;
    assert_eq!(list["deliveries"], json!([]));
    Ok(())
}

#[tokio::test]
async fn a_token_reads_by_its_scopes_and_never_writes() -> R {
    let e = env().await?;
    let mut c = e.db.pool.acquire().await?;
    let bytes = serde_json::to_vec(&manifest())?;
    ownhealth_genome::delivery::import_manifest(
        &mut c,
        &e.rt.settings.genome_roots,
        e.fam.profile("alex"),
        &bytes,
        &[],
        None,
    )
    .await?;
    drop(c);

    let list = deliveries::list(&e.rt, &e.token(&["read:genome"]), "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(list["can_manage"], false);
    assert_eq!(list["roots"], json!([]));
    assert_eq!(list["deliveries"][0]["assets"], json!([]));
    assert_eq!(list["withheld"]["raw"], 2);
    e.assert_no_path(&list);

    let list = deliveries::list(&e.rt, &e.token(&["read:genome", "read:genome_raw"]), "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(list["deliveries"][0]["assets"].as_array().map(Vec::len), Some(2));
    e.assert_no_path(&list);

    assert!(deliveries::list(&e.rt, &e.token(&["read:labs"]), "alex").await.is_err());
    let mut body = Map::new();
    body.insert("manifest".into(), json!(manifest().to_string()));
    let refused = deliveries::review(&e.rt, &e.token(&["read:genome", "read:genome_raw"]), "alex", &body).await;
    assert!(refused.is_err());

    // every read wrote an audit row with identifiers only
    let tools: Vec<Option<String>> = sqlx::query_scalar(
        "select tool from audit_event where profile_id = $1 and resource_type = 'genome_asset' order by id",
    )
    .bind(e.fam.profile("alex"))
    .fetch_all(&e.db.pool)
    .await?;
    assert_eq!(tools.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_caregiver_without_genome_access_sees_nothing() -> R {
    let e = env().await?;
    let (status, out) = e.get("alex", "/api/profiles/carmen/genome/deliveries").await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    Ok(())
}

#[tokio::test]
async fn a_guardian_manages_deliveries_only_while_the_profile_is_a_minors() -> R {
    let e = env().await?;
    let body = json!({"manifest": manifest().to_string()});
    let (status, list) = e.get("alex", "/api/profiles/lucia/genome/deliveries").await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["can_manage"], true, "{list}");
    let (status, review) = e
        .post(
            "alex",
            true,
            "/api/profiles/lucia/genome/deliveries/review",
            body.clone(),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{review}");

    // the same guardian grant once Lucía is an adult: reads, never records
    sqlx::query("update profile set birth_date = '1990-01-01' where id = $1")
        .bind(e.fam.profile("lucia"))
        .execute(&e.db.pool)
        .await?;
    let (status, list) = e.get("alex", "/api/profiles/lucia/genome/deliveries").await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["can_manage"], false, "{list}");
    assert_eq!(list["roots"], json!([]));
    let (status, out) = e
        .post("alex", true, "/api/profiles/lucia/genome/deliveries/review", body)
        .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    Ok(())
}
