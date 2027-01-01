//! The minor rule must not say that a child has a hidden result (#561). Two children have the same genome file, but
//! one file also holds results the rule keeps back. Every answer is the same for both. All data is made up.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Request, StatusCode, header};
use ownhealth_api::routes::genome::{self, events::events};
use ownhealth_auth::sessions;
use ownhealth_auth::testing::sha256_hex;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, all_scopes, create_user, effective_permission, set_grant};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{CYCLE_DOC_TYPE, DigestKey, NewDocument, create_document, import_transfer};
use ownhealth_core::provenance::{SrcIn, create_src};
use ownhealth_core::review::{
    ChangeDraft, ChangeOp, MCP_CHANGE_KIND, McpChange, ReviewItem, ReviewItemIn, create_item,
};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{clinvar, fact_id, synthetic, withdrawal};
use ownhealth_mcp::review_shown::{SCAN_BATCH, shown_per_document};
use ownhealth_ops::export::{ExportReach, export_profile_for};
use regex::{Captures, Regex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::ConnectOptions;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing::metadata::LevelFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
    token: String,
    token_id: Uuid,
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
    let token = create_token(
        &mut c,
        &TokenIn {
            user_id: fam.user("alex"),
            label: "test agent",
            profile_ids: vec![fam.profile("lucia"), fam.profile("alex")],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    Ok(Env {
        db,
        _dir: dir,
        rt,
        app,
        fam,
        token: token.plaintext,
        token_id: token.id,
    })
}

const WITHHELD: &str = "A withheld result changed in ClinVar.";
const CHANGED: &str = "A result you carry changed in ClinVar.";

/// A drug-response call in CFTR: the minor rule keeps it back.
fn hidden_call() -> Value {
    json!({
        "id": fact_id("pgx", "CFTR", "CFTR"),
        "category": "pgx",
        "gene": "CFTR",
        "variants": [{
            "chrom": "chr7", "pos": 117_559_590, "ref": "ATCT", "alt": "A", "rsid": "rs113993960",
            "vrs_id": synthetic::vrs_id("chr7", 117_559_590, "ATCT", "A"),
            "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
        }],
        "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
        "summary": "A made-up drug-response call.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

impl Env {
    /// The child's genome file, with the results the rule keeps back or without them.
    async fn child(&self, hidden: bool) -> R {
        let lucia = self.fam.profile("lucia");
        let mut doc = synthetic::lucia_facts();
        // the gene of the hidden results was read: a file without a call in it says so
        if let Some(coverage) = doc["coverage"].as_array_mut() {
            for gene in ["CFTR", "CYP2C19"] {
                coverage.push(json!({"scope": "gene", "id": gene, "panel": "cpic", "state": "assessed"}));
            }
        }
        if let Some(facts) = doc["facts"].as_array_mut() {
            if hidden {
                facts.push(hidden_call());
                let alex = synthetic::alex_facts();
                let drug_call = alex["facts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|f| f["gene"] == "CYP2C19");
                facts.extend(drug_call.cloned());
            } else {
                facts.retain(|f| f["gene"] == "TPMT");
            }
        }
        let mut c = self.db.pool.acquire().await?;
        // Sam only reads here: an id that does not exist and a hidden alert get one answer from a reader too
        set_grant(&mut c, self.fam.user("sam"), lucia, "viewer", None, None, None).await?;
        let (house, name) = (self.fam.household_id, "genome-facts.json");
        let (_, summary) = synthetic::seed_genome(&mut c, &self.rt.blobs, house, lucia, &doc, &[], name, None).await?;
        // the import that read the file, with its count of every fact
        sqlx::query(
            "insert into job (kind, payload, state, result) values ('import.genome_facts', \
             jsonb_build_object('profile_id', $1::text, 'filename', $2::text), 'done', $3)",
        )
        .bind(lucia.to_string())
        .bind(name)
        .bind(summary.to_value())
        .execute(&mut *c)
        .await?;
        self.old_entries("lucia", hidden).await?;
        // a daily state of an older version, with the number of hidden results and the hash over it
        let n = 2 * i32::from(hidden);
        let state = json!({"state_hash": format!("sha256:0{n}"), "withheld": if hidden {
            json!({"sensitive": n, "minor_rule": n})
        } else {
            Value::Null
        }});
        sqlx::query(
            "insert into state_snapshot (profile_id, as_of, rules_version, rules_sha256, derivation_version, \
             state_hash, body) values ($1, '2026-05-01', 'test', '\\x00', 'test', decode($2, 'hex'), $3)",
        )
        .bind(lucia)
        .bind(format!("0{n}"))
        .bind(state)
        .execute(&mut *c)
        .await?;
        if !hidden {
            return Ok(());
        }
        // one hidden result changed in ClinVar, and one was withdrawn
        self.alert(self.event("lucia", "carrier").await?, true).await?;
        withdrawal::withdraw(&mut c, lucia, &hidden_id("APOE"), "a made-up reason", None).await?;
        // a call that would answer the drug check, kept back
        let kept_back = sqlx::query("update genome_finding set carrier = true where gene = 'CYP2C19'")
            .execute(&mut *c)
            .await?;
        anyhow::ensure!(kept_back.rows_affected() == 1);
        Ok(())
    }

    /// A ClinVar change on file for the person, with one flag of the rule or none (`""`), as this version stores it.
    async fn event(&self, slug: &str, flag: &str) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "with e as (insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, id, 999001, \
             'significance_changed', 'CFTR', $2 = 'sensitive', $2 = 'adult_onset', $2 = 'carrier', '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', '2026-10-12', true, \
             case when $2 = '' then (select f.fact_id from genome_finding f where f.dataset_id = genome_dataset.id \
             and not (f.sensitive or f.adult_onset or f.carrier) order by f.fact_id limit 1) end from genome_dataset \
             where profile_id = $1 returning id) insert into genome_event_reader (event_id) select id from e returning event_id",
        )
        .bind(self.fam.profile(slug))
        .bind(flag)
        .fetch_one(&self.db.pool)
        .await?)
    }

    /// The person's open alert of a change, worded as the ClinVar check words it when it raises one. The guardians of a
    /// minor get their own, if they can read the change.
    async fn alert(&self, event: Uuid, withheld: bool) -> anyhow::Result<Uuid> {
        let words = if withheld { WITHHELD } else { CHANGED };
        let payload = json!({"event_id": event, "withheld": withheld, "unconfirmed": false, "summary": words,
            "summary_en": words, "release_from": "2026-10-05", "release_to": "2026-10-12"});
        let (alert, person): (Uuid, Uuid) = sqlx::query_as(
            "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, document_id, reasons, payload) \
             select p.household_id, e.profile_id, 'genome_reinterpretation', 'genome_event', e.id, d.document_id, \
             '{clinvar_change}', $2 from genome_event e join genome_dataset d on d.id = e.dataset_id \
             join profile p on p.id = e.profile_id where e.id = $1 returning id, profile_id",
        )
        .bind(event)
        .bind(payload)
        .fetch_one(&self.db.pool)
        .await?;
        let mut c = self.db.pool.acquire().await?;
        let minor = !clinvar::minors_among(&mut c, &[person]).await?.is_empty();
        sqlx::query(
            "insert into clinvar_alert (item_id, profile_id, variation_id, release_to, minor, for_a_minor) \
             select $1, profile_id, variation_id, release_to, false, $3 from genome_event where id = $2",
        )
        .bind(alert)
        .bind(event)
        .bind(minor)
        .execute(&mut *c)
        .await?;
        drop(c);
        self.settle_alerts(person).await?;
        Ok(alert)
    }

    /// The end of a comparison: the alerts of each reader follow the changes on file.
    async fn settle_alerts(&self, person: Uuid) -> R {
        let mut tx = self.db.pool.begin().await?;
        withdrawal::lock_person(&mut tx, person).await?;
        clinvar::settle_alerts(&mut tx, person).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn settle(&self, slug: &str) -> R {
        self.settle_alerts(self.fam.profile(slug)).await
    }

    /// The one alert of the guardians on file.
    async fn guardians_alert(&self) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar("select item_id from clinvar_alert where minor")
            .fetch_one(&self.db.pool)
            .await?)
    }

    /// The owner of the household sets the age of majority in the app.
    async fn household_says(&self, years: i32) -> R {
        self.set("/api/household/settings", json!({"age_of_majority": years}))
            .await
    }

    /// The owner changes a setting on the settings page, after a fresh sign-in.
    async fn set(&self, uri: &str, setting: Value) -> R {
        let mut c = self.db.pool.acquire().await?;
        let secret = sessions::create_session(&mut c, self.fam.user("alex"), None, None, "passkey").await?;
        drop(c);
        let req = Request::put(uri)
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(setting.to_string()))?;
        let res = self.app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK, "{setting}");
        Ok(())
    }

    /// The answer of the app to `who`: the status and the body.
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

    /// The ZIP archive of the person as the guardian gets it.
    async fn zip(&self, slug: &str) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
        let mut c = self.db.pool.acquire().await?;
        let secret = sessions::create_session(&mut c, self.fam.user("alex"), None, None, "passkey").await?;
        drop(c);
        let req = Request::post(format!("/api/profiles/{slug}/export"))
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"fmt": "zip"}).to_string()))?;
        let res = self.app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        ownhealth_auth::testing::unzip(&to_bytes(res.into_body(), 1 << 26).await?)
    }

    /// The rows of each file of the archive, and what its manifest counts.
    async fn archive(&self, slug: &str) -> anyhow::Result<Vec<(String, Vec<Value>)>> {
        let mut out = Vec::new();
        for (name, body) in self.zip(slug).await? {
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

    /// The words of the person's open ClinVar alerts in the inbox. The counts say the same number.
    async fn alerts(&self, slug: &str) -> anyhow::Result<Vec<String>> {
        let uri = format!("/api/review?status=open&profile={slug}&kind=genome_reinterpretation");
        let (status, list) = self.app("alex", None, &uri).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        let items = list["items"].as_array().cloned().unwrap_or_default();
        let counted = list["open_by_kind"]["genome_reinterpretation"].as_u64().unwrap_or(0);
        assert_eq!(counted, items.len() as u64, "{list}");
        for item in &items {
            let uri = format!("/api/review/{}", item["id"].as_str().unwrap_or_default());
            let (status, one) = self.app("alex", None, &uri).await?;
            assert_eq!(status, StatusCode::OK, "{one}");
            assert_eq!(one["payload"], item["payload"]);
            let withheld = item["payload"]["withheld"] == true;
            assert_eq!(item["payload"]["summary"], if withheld { WITHHELD } else { CHANGED });
        }
        let words = |i: &Value| i["payload"]["summary_en"].as_str().unwrap_or_default().to_string();
        Ok(items.iter().map(words).collect())
    }

    /// A genome file with a control character in the summary of one gene's fact, imported for the person: the
    /// error it ends with, stored as a failed job and its inbox item store it.
    async fn failed_import(&self, slug: &str, mut doc: Value, gene: &str) -> anyhow::Result<String> {
        for fact in doc["facts"].as_array_mut().into_iter().flatten() {
            if fact["gene"] == gene {
                fact["summary"] = json!("a made-up \u{1} summary");
            }
        }
        let (house, person) = (self.fam.household_id, self.fam.profile(slug));
        let mut tx = self.db.pool.begin().await?;
        let read = synthetic::seed_genome(&mut tx, &self.rt.blobs, house, person, &doc, &[], "a.json", None).await;
        tx.rollback().await?;
        let error = format!("ValueError: {}", read.err().map(|e| e.to_string()).unwrap_or_default());
        assert!(error.contains("control characters are not allowed"), "{error}");
        let job: i64 = sqlx::query_scalar(
            "insert into job (kind, payload, state, last_error) values ('import.genome_facts', \
             jsonb_build_object('profile_id', $1::text, 'filename', 'a.json'), 'dead', $2) returning id",
        )
        .bind(person.to_string())
        .bind(&error)
        .fetch_one(&self.db.pool)
        .await?;
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload) values ($1, $2, 'job_failed', $3)",
        )
        .bind(house)
        .bind(person)
        .bind(json!({"job_id": job, "kind": "import.genome_facts", "attempts": 1, "error": error}))
        .execute(&self.db.pool)
        .await?;
        Ok(error)
    }

    /// Log entries as a version before this rule wrote them: a page of genome results, an agent's reads of
    /// genome results and of something else, each with the number of hidden results and their ids, and two sources
    /// opened by their id. The agent is the one that asks here: an agent reads the numbers of its own entries only.
    async fn old_entries(&self, slug: &str, hidden: bool) -> R {
        let mut c = self.db.pool.acquire().await?;
        let mut ids = vec![fact_id("pgx", "TPMT", "TPMT")];
        if hidden {
            ids.extend([hidden_id("APOE"), hidden_id("CFTR")]);
        }
        let (rows, n) = (i32::try_from(ids.len())?, 2 * i32::from(hidden));
        let entry = |via: &str, tool: &str, withheld: Value| AuditEvent {
            actor_id: Some(self.fam.user("alex")),
            token_id: (via == "mcp").then_some(self.token_id),
            tool: Some(tool.into()),
            profile_id: Some(self.fam.profile(slug)),
            rows_out: Some(4),
            withheld: Some(withheld),
            ..AuditEvent::new(if via == "mcp" { "token" } else { "user" }, via, "read")
        };
        let page = AuditEvent {
            resource_type: Some("genome_finding".into()),
            resource_ids: Some(ids),
            src_ids: Some((0..rows).map(|i| format!("src_madeup{i}")).collect()),
            rows_out: Some(rows),
            bytes_out: Some(100 * rows),
            ..entry(
                "ui",
                "GET /api/profiles/{p}/genome",
                json!({"sensitive": n, "minor_rule": n}),
            )
        };
        write_audit(&mut c, &page).await?;
        let by_agent = AuditEvent {
            resource_type: page.resource_type.clone(),
            resource_ids: page.resource_ids.clone(),
            src_ids: page.src_ids.clone(),
            rows_out: page.rows_out,
            ..entry("mcp", "get_genome_findings", json!({"sensitive": n, "minor_rule": n}))
        };
        write_audit(&mut c, &by_agent).await?;
        let mut cited = vec!["src_madeup".to_string()];
        if hidden {
            cited.push("src_g_madeup".into());
        }
        let other = AuditEvent {
            src_ids: Some(cited),
            ..entry(
                "mcp",
                "get_labs",
                json!({"sensitive": n, "by_scope": ["notes"], "minor_rule": n}),
            )
        };
        write_audit(&mut c, &other).await?;
        // a source opened by its id, by an agent and in the app
        for (via, tool, about) in [("mcp", "get_source", None), ("ui", "GET /api/sources", Some("src"))] {
            let opened = AuditEvent {
                resource_type: about.map(str::to_string),
                src_ids: Some(vec!["src_g_madeup".into()]),
                ..entry(via, tool, json!({}))
            };
            write_audit(&mut c, &opened).await?;
        }
        Ok(())
    }

    /// The log about the person: the page, who read the data, and what an agent reads of it. Ids become their
    /// number, because they differ between two databases.
    async fn log(&self, slug: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let mut out = Vec::new();
        for uri in [
            format!("/api/audit?limit=500&profile={slug}"),
            format!("/api/audit/who?profile={slug}"),
        ] {
            let (status, page) = self.app("alex", None, &uri).await?;
            assert_eq!(status, StatusCode::OK, "{uri}: {page}");
            out.push((uri, page["items"].clone()));
        }
        let uri = format!("ownhealth://profile/{slug}/access-log");
        let said = self.agent("resources/read", &uri, json!({"uri": uri})).await?;
        let text = said["result"]["contents"][0]["text"].as_str().unwrap_or_default();
        let entries = serde_json::from_str::<Value>(text)?["entries"].clone();
        out.push((uri, entries));
        for (uri, entries) in &mut out {
            let list = entries.as_array_mut().into_iter().flatten();
            let mut n = 0;
            for entry in list.filter_map(Value::as_object_mut) {
                n += 1;
                for time in ["ts", "first_ts", "last_ts"] {
                    entry.shift_remove(time);
                }
                for ids in ["resource_ids", "src_ids"] {
                    if let Some(ids) = entry.get_mut(ids) {
                        *ids = json!(ids.as_array().map(Vec::len));
                    }
                }
            }
            assert!(n > 0, "{uri} shows no entry");
        }
        Ok(out)
    }

    /// What the app tells the guardian about the person's failed import: the job, the inbox, the item and the
    /// archive.
    async fn import_errors(&self, slug: &str) -> anyhow::Result<Vec<String>> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let (_, jobs) = self.app("alex", None, "/api/jobs").await?;
        let uri = format!("/api/review?status=open&profile={slug}&kind=job_failed");
        let (_, list) = self.app("alex", None, &uri).await?;
        let item = &list["items"][0];
        let (_, one) = self
            .app("alex", None, &format!("/api/review/{}", text(&item["id"])))
            .await?;
        let archive = self.archive(slug).await?;
        let items = archive.iter().find(|(file, _)| file == "ownhealth/review_item.ndjson");
        let mut items = items.iter().flat_map(|(_, rows)| rows);
        let stored = items
            .find(|row| row["kind"] == "job_failed")
            .cloned()
            .unwrap_or_default();
        Ok(vec![
            text(&stored["payload"]["error"]),
            text(&jobs["jobs"][0]["last_error"]),
            text(&item["payload"]["error"]),
            text(&one["payload"]["error"]),
        ])
    }

    async fn born(&self, slug: &str, years_ago: u32) -> R {
        sqlx::query(
            "update profile set birth_date = (now() - make_interval(years => $2, days => 2))::date where id = $1",
        )
        .bind(self.fam.profile(slug))
        .bind(i32::try_from(years_ago)?)
        .execute(&self.db.pool)
        .await?;
        Ok(())
    }

    async fn majority(&self, age: i32) -> R {
        sqlx::query("insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', $2)")
            .bind(self.fam.household_id)
            .bind(json!(age))
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }

    async fn switch(&self, slug: &str, on: bool) -> R {
        sqlx::query("update profile set genome_sensitive_ui = $2 where id = $1")
            .bind(self.fam.profile(slug))
            .bind(on)
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }

    fn guardian(&self) -> Principal {
        Principal::session(self.fam.user("alex"), self.fam.household_id)
    }

    async fn tool(&self, name: &str, args: Value) -> anyhow::Result<Value> {
        let call = json!({"name": name, "arguments": args});
        let mut body = self.agent("tools/call", name, call.clone()).await?;
        // a test that reads many pages goes over the calls per second of one token
        while let Some(wait) = body["result"]["structuredContent"]["retry_after_s"].as_f64() {
            tokio::time::sleep(std::time::Duration::from_secs_f64(wait)).await;
            body = self.agent("tools/call", name, call.clone()).await?;
        }
        // two answers that are the same error compare nothing.
        assert!(body["result"].is_object(), "{name}: {body}");
        if name != "lookup_variant" {
            assert_ne!(body["result"]["isError"], true, "{name}: {body}");
        } else if body["result"]["isError"] == true {
            // the only refusal that this fixture gives: a position that nothing in the answer may tell of
            let code = &body["result"]["structuredContent"]["code"];
            assert_eq!(code, "rsid_unknown", "{name}: {body}");
        }
        assert!(body["result"]["structuredContent"].is_object(), "{name}: {body}");
        Ok(body["result"]["structuredContent"].clone())
    }

    async fn agent(&self, method: &str, name: &str, mut params: Value) -> anyhow::Result<Value> {
        params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                 "io.modelcontextprotocol/clientCapabilities": {}});
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", method)
            .header("mcp-name", name)
            .body(Body::from(call.to_string()))?;
        let res = ownhealth_mcp::router(self.rt.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        Ok(serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await?)?)
    }

    /// Every answer about the child's genome, by name.
    async fn answers(&self) -> anyhow::Result<Vec<(String, Value)>> {
        let (rt, who) = (&self.rt, self.guardian());
        let failed = |e| anyhow::anyhow!("{e:?}");
        let mut out = Vec::new();
        for level in ["E2", "E4"] {
            let page = genome::overview(rt, &who, "lucia", Some(level)).await.map_err(failed)?;
            out.push((format!("page {level}"), page));
        }
        let changes = events(rt, &who, "lucia").await.map_err(failed)?;
        out.push(("page changes".into(), changes));
        let withdrawn = genome::withdrawn(rt, &who, "lucia").await.map_err(failed)?;
        out.push(("page withdrawn".into(), withdrawn));

        let mut c = self.db.pool.acquire().await?;
        let lucia = self.fam.profile("lucia");
        let day = chrono::Utc::now().date_naive();
        let opts = ownhealth_rules::summary::Options {
            lang: "en".into(),
            specialty: "gp".into(),
            sensitive_open: true,
            as_of: day,
        };
        let sheet = ownhealth_rules::summary::build(&mut c, lucia, &all_scopes(), &opts).await?;
        out.push((
            "printed summary".into(),
            json!({"genome": sheet["genome"], "withheld": sheet["withheld"]}),
        ));
        let home = ownhealth_rules::dashboard(&mut c, lucia, day, "en", &all_scopes()).await?;
        out.push(("home page".into(), home["genome"].clone()));
        drop(c);

        for query in [
            json!({}),
            json!({"min_evidence": "E4"}),
            json!({"gene": "CFTR"}),
            json!({"gene": "APOE"}),
            json!({"gene": "TPMT"}),
            json!({"category": "carrier"}),
            json!({"category": "pgx"}),
            json!({"category": "prs"}),
            json!({"category": "carrier", "gene": "CFTR"}),
        ] {
            let mut args = query.clone();
            args["profile"] = json!("lucia");
            let found = self.tool("get_genome_findings", args).await?;
            out.push((format!("agent findings {query}"), found));
        }
        for (name, args) in [
            ("list_genome_comparisons", json!({"profile": "lucia", "view": "events"})),
            (
                "list_genome_comparisons",
                json!({"profile": "lucia", "view": "datasets"}),
            ),
            ("check_drug", json!({"profile": "lucia", "drug": "clopidogrel"})),
            (
                "check_drug",
                json!({"profile": "lucia", "drug": "clopidogrel", "as_of": "2060-01-01"}),
            ),
            ("lookup_variant", json!({"profile": "lucia", "rsid": "rs113993960"})),
        ] {
            let what = format!("agent {name} {args}");
            out.push((what, self.tool(name, args).await?));
        }
        // today, and on a day on which the child is of age
        for args in [
            json!({"profile": "lucia"}),
            json!({"profile": "lucia", "as_of": "2060-01-01"}),
        ] {
            let status = self.tool("get_health_status", args.clone()).await?;
            assert!(status["withheld"].is_object(), "{args}: {status}");
            out.push((
                format!("agent health status {args}"),
                json!({"withheld": status["withheld"], "limitations": status["limitations"],
                    "data": status["data"]}),
            ));
        }

        // the inbox, its counts, and an alert asked for by its id
        for uri in [
            "/api/review",
            "/api/review?status=",
            "/api/review?profile=lucia",
            "/api/review?profile=lucia&kind=genome_reinterpretation",
        ] {
            let (status, list) = self.app("alex", None, uri).await?;
            assert_eq!(status, StatusCode::OK, "{uri}: {list}");
            out.push((format!("inbox {uri}"), list));
        }
        for (uri, at) in [
            ("/api/me", "/review_open"),
            ("/api/profiles/lucia/dashboard", "/review_open"),
        ] {
            let (_, page) = self.app("alex", None, uri).await?;
            let open = page.pointer(at).cloned();
            assert!(open.as_ref().is_some_and(Value::is_number), "{uri}: {page}");
            out.push((format!("open items on {uri}"), json!(open)));
        }
        let (status, files) = self.app("alex", None, "/api/profiles/lucia/documents").await?;
        assert_eq!(status, StatusCode::OK, "{files}");
        let mut open = Vec::new();
        values_of(&files, "open_review", &mut open);
        out.push(("open items of each file".into(), json!(open)));
        let alert: Option<Uuid> =
            sqlx::query_scalar("select id from review_item where kind = 'genome_reinterpretation'")
                .fetch_optional(&self.db.pool)
                .await?;
        let id = alert.unwrap_or_else(Uuid::new_v4);
        for who in ["alex", "sam"] {
            for (what, post) in [
                ("", None),
                ("/accept", Some(())),
                ("/reject", Some(())),
                ("/dismiss", Some(())),
            ] {
                let body = post.map(|()| json!({"reason": "a made-up reason"}));
                let (status, said) = self.app(who, body, &format!("/api/review/{id}{what}")).await?;
                out.push((
                    format!("alert by its id {what} as {who}"),
                    json!([status.as_u16(), said.to_string().replace(&id.to_string(), "id")]),
                ));
            }
        }

        // a hidden result by its id, beside an id that is no result
        for (what, id) in [
            ("on file or not", hidden_id("CFTR")),
            ("withdrawn or not", hidden_id("APOE")),
        ] {
            for reason in ["a made-up reason", ""] {
                let r = genome::withdraw_finding(rt, &who, "lucia", &id, reason).await;
                out.push((format!("withdraw {what} {reason:?}"), json!(format!("{r:?}"))));
            }
            let r = genome::restore_finding(rt, &who, "lucia", &id, Uuid::nil()).await;
            out.push((format!("restore {what}"), json!(format!("{r:?}"))));
        }
        // the archive, twice: the second one also holds the log entry of the first
        for time in ["first", "second"] {
            for (file, rows) in self.archive("lucia").await? {
                // `same_words` leaves the hash out, and the hash of an old state covers the number
                for state in rows.iter().filter(|_| file == "ownhealth/state_snapshot.ndjson") {
                    assert_eq!(
                        json!([state["state_hash"], state["body"]["state_hash"]]),
                        json!([null, null])
                    );
                }
                let mut rows: Vec<String> = rows.into_iter().map(|row| stored_words(row).to_string()).collect();
                rows.sort();
                out.push((format!("{time} archive {file}"), json!(rows)));
            }
        }
        // the import of the file, and what its retraction names: last, because the file is gone after it
        let doc: String =
            sqlx::query_scalar("select result->>'document_id' from job where kind = 'import.genome_facts'")
                .fetch_one(&self.db.pool)
                .await?;
        let (status, jobs) = self.app("alex", None, "/api/jobs").await?;
        assert_eq!(status, StatusCode::OK, "{jobs}");
        let imports = jobs["jobs"].as_array().into_iter().flatten();
        let import = imports.into_iter().find(|j| j["kind"] == "import.genome_facts");
        let import = import.cloned().unwrap_or_default();
        assert_eq!(import["result"]["document_id"], json!(doc), "{jobs}");
        let shown = json!([
            import["state"],
            import["filename"],
            import["last_error"],
            import["result"]
        ]);
        out.push((
            "import of the file".into(),
            json!(shown.to_string().replace(&doc, "doc")),
        ));
        let why = json!({"reason": "a made-up reason"});
        let (status, said) = self
            .app("alex", Some(why), &format!("/api/documents/{doc}/retract"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{said}");
        let named = said["retracted_records"].as_object().cloned().unwrap_or_default();
        let named: Vec<(String, usize)> = named
            .into_iter()
            .map(|(k, ids)| (k, ids.as_array().map_or(0, Vec::len)))
            .collect();
        assert!(!named.is_empty(), "{said}");
        out.push(("records the retraction names".into(), json!(named)));
        let kept: i64 =
            sqlx::query_scalar("select count(*) from genome_finding where status in ('current', 'provisional')")
                .fetch_one(&self.db.pool)
                .await?;
        assert_eq!(kept, 0, "the retraction takes the hidden findings too");
        // the withdrawal of a hidden finding is still open after its file is gone
        let id = hidden_id("APOE");
        let r = genome::withdraw_finding(rt, &who, "lucia", &id, "a made-up reason").await;
        out.push(("withdraw after the retraction".into(), json!(format!("{r:?}"))));
        let r = genome::restore_finding(rt, &who, "lucia", &id, Uuid::nil()).await;
        out.push(("restore after the retraction".into(), json!(format!("{r:?}"))));
        // last: the log of every read above, after the two entries of an older version
        out.extend(self.log("lucia").await?);
        Ok(out.into_iter().map(|(k, v)| (k, same_words(v))).collect())
    }
}

/// Every value under `key`, at any depth.
fn values_of(v: &Value, key: &str, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => m.iter().for_each(|(k, v)| {
            if k == key {
                out.push(v.clone());
            }
            values_of(v, key, out);
        }),
        Value::Array(a) => a.iter().for_each(|v| values_of(v, key, out)),
        _ => {}
    }
}

/// The id of a result the rule keeps back.
fn hidden_id(gene: &str) -> String {
    let facts = synthetic::lucia_facts();
    let own = |f: &&Value| f["gene"] == gene;
    let fact = facts["facts"].as_array().into_iter().flatten().find(own);
    fact.and_then(|f| f["id"].as_str()).unwrap_or_default().to_string()
}

/// A stored row without what differs between any two databases, in every column.
fn stored_words(row: Value) -> Value {
    // the hash of a page cursor covers the id of the last row on that page
    let own =
        "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9-]{10}T[0-9:.]{8,}(Z|[+-][0-9:]{5})|[0-9a-f]{64}|h:[0-9a-f]{12}";
    let text = same_words(row).to_string();
    let text = Regex::new(own).map_or(text.clone(), |r| r.replace_all(&text, "own").into_owned());
    serde_json::from_str(&text).unwrap_or_default()
}

/// The answer without what differs between any two databases: row ids, source ids and times.
fn same_words(v: Value) -> Value {
    // the hash of a status covers the ids of its rows, which differ between two databases
    const OWN: [&str; 7] = [
        "src",
        "state_hash",
        "imported_at",
        "generated_at",
        "created_at",
        "budget",
        "raw_files",
    ];
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter(|(k, v)| {
                    let row = k == "id" && !v.as_str().is_some_and(|id| id.starts_with("f_"));
                    !row && !OWN.contains(&k.as_str())
                })
                .map(|(k, v)| (k, same_words(v)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(same_words).collect()),
        Value::String(s) => {
            let src = Regex::new("src_[0-9a-z_]+").map_or(s.clone(), |r| r.replace_all(&s, "src").into_owned());
            json!(src)
        }
        other => other,
    }
}

#[tokio::test]
async fn a_child_with_a_hidden_result_and_one_without_get_the_same_answers() -> R {
    let (with, without) = (env().await?, env().await?);
    with.child(true).await?;
    without.child(false).await?;
    // the results are on file, and the rule keeps them back
    let hidden: i64 =
        sqlx::query_scalar("select count(*) from genome_finding where sensitive or adult_onset or carrier")
            .fetch_one(&with.db.pool)
            .await?;
    assert!(hidden >= 3, "{hidden}");
    let alerts: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'genome_reinterpretation'")
        .fetch_one(&with.db.pool)
        .await?;
    assert_eq!(alerts, 1);
    let (a, b) = (with.answers().await?, without.answers().await?);
    assert_eq!(a.len(), b.len());
    let differ: Vec<String> = a
        .iter()
        .zip(&b)
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("{}\n  with a hidden result: {}\n  without one: {}", a.0, a.1, b.1))
        .collect();
    assert!(
        differ.is_empty(),
        "{} answers differ:\n{}",
        differ.len(),
        differ.join("\n")
    );
    Ok(())
}

/// The error of a child's failed import says the same whether the fact at fault is hidden or not, and an adult's
/// names the fact.
#[tokio::test]
async fn a_failed_import_of_a_child_names_no_single_fact() -> R {
    let mut told = Vec::new();
    for gene in ["APOE", "TPMT"] {
        let e = env().await?;
        let stored = e.failed_import("lucia", synthetic::lucia_facts(), gene).await?;
        assert!(stored.contains("$.facts["), "{stored}");
        let errors = e.import_errors("lucia").await?;
        for error in &errors {
            assert!(!error.contains("$.facts["), "{gene}: {error}");
            assert!(
                error.contains(ownhealth_genome::ingest::MINOR_FACT_PROBLEM),
                "{gene}: {error}"
            );
        }
        told.push(errors);
    }
    assert_eq!(told[0], told[1]);

    let e = env().await?;
    let stored = e.failed_import("alex", synthetic::alex_facts(), "CYP2C19").await?;
    assert_eq!(e.import_errors("alex").await?, vec![stored; 4]);
    Ok(())
}

/// 1 says that the rule applies to the person: a child without a genome file has it, an adult does not.
#[tokio::test]
async fn the_field_says_whether_the_rule_applies_to_the_person() -> R {
    let e = env().await?;
    for (who, applies) in [("lucia", 1), ("alex", 0)] {
        let page = genome::overview(&e.rt, &e.guardian(), who, None)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(page["withheld"]["minor_rule"], applies, "{who}: {page}");
        let found = e.tool("get_genome_findings", json!({"profile": who})).await?;
        assert_eq!(found["withheld"]["minor_rule"], applies, "{who}: {found}");
    }
    Ok(())
}

/// An alert the rule keeps back is stored and does not show. It shows by the normal rules once the person is of
/// age: only the switch for sensitive results still withholds its words.
#[tokio::test]
async fn a_hidden_alert_of_a_child_shows_once_the_child_is_of_age() -> R {
    let flags = ["carrier", "adult_onset", "sensitive"];
    for (flag, older_app) in flags.into_iter().flat_map(|flag| [(flag, false), (flag, true)]) {
        let e = env().await?;
        e.child(false).await?;
        let alert = e.alert(e.event("lucia", flag).await?, true).await?;
        assert_eq!(e.alerts("lucia").await?, Vec::<String>::new(), "{flag}");
        let stored: (String, bool) =
            sqlx::query_as("select status, (payload ->> 'withheld')::boolean from review_item where id = $1")
                .bind(alert)
                .fetch_one(&e.db.pool)
                .await?;
        assert_eq!(stored, ("open".to_string(), true), "{flag}");

        if older_app {
            sqlx::query("update clinvar_alert set for_a_minor = null")
                .execute(&e.db.pool)
                .await?;
        }
        // the alert is four days old, and the birthday was two days ago
        sqlx::query("update review_item set created_at = now() - interval '4 days' where id = $1")
            .bind(alert)
            .execute(&e.db.pool)
            .await?;
        e.born("lucia", 18).await?;
        let first = if flag == "sensitive" { WITHHELD } else { CHANGED };
        assert_eq!(e.alerts("lucia").await?, [first], "{flag}");
        e.switch("lucia", true).await?;
        assert_eq!(e.alerts("lucia").await?, [CHANGED], "{flag}");
    }
    Ok(())
}

/// The household lowers its age of majority: the alert was raised while the rule kept it back, and the day it was
/// raised no longer says so. Its words follow the normal rules all the same.
#[tokio::test]
async fn a_lower_age_of_majority_ends_the_withheld_words() -> R {
    for (flag, first) in [("carrier", CHANGED), ("sensitive", WITHHELD)] {
        let e = env().await?;
        e.child(false).await?;
        e.born("lucia", 17).await?;
        e.alert(e.event("lucia", flag).await?, true).await?;
        assert_eq!(e.alerts("lucia").await?, Vec::<String>::new(), "{flag}");
        e.majority(16).await?;
        assert_eq!(e.alerts("lucia").await?, [first], "{flag}");
        e.switch("lucia", true).await?;
        assert_eq!(e.alerts("lucia").await?, [CHANGED], "{flag}: the switch is on");
    }
    Ok(())
}

/// A change the rule lets through alerts as for anyone: at once, and also when the first alert was hidden and a
/// newer reading of the same change is not.
#[tokio::test]
async fn an_alert_the_rule_lets_through_shows_for_a_child() -> R {
    let e = env().await?;
    e.child(false).await?;
    e.alert(e.event("lucia", "").await?, false).await?;
    assert_eq!(e.alerts("lucia").await?, [CHANGED]);

    let e = env().await?;
    e.child(false).await?;
    e.alert(e.event("lucia", "carrier").await?, true).await?;
    assert_eq!(e.alerts("lucia").await?, Vec::<String>::new());
    e.event("lucia", "").await?;
    e.settle("lucia").await?;
    assert_eq!(e.alerts("lucia").await?, [CHANGED]);
    Ok(())
}

/// Two variants in one gene show each other to a child's guardians. While one is withdrawn, the alert about the other
/// does not show; after a restore it shows with its own words again (#580), unless another reason withholds it.
#[tokio::test]
async fn an_alert_gets_its_words_back_when_the_second_variant_is_restored() -> R {
    let one = |pos: i64, reference: &str, alt: &str, rsid: &str| {
        let vrs = synthetic::vrs_id("chr6", pos, reference, alt);
        json!({
            "id": fact_id("monogenic_pathogenic", "HFE", &vrs),
            "category": "monogenic_pathogenic",
            "gene": "HFE",
            "variants": [{"chrom": "chr6", "pos": pos, "ref": reference, "alt": alt, "rsid": rsid, "vrs_id": vrs,
                "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "SYNTHETIC-TEXT",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        })
    };
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("SF-01");
    doc["facts"] = json!([
        one(26_092_913, "G", "A", "rs999000560"),
        one(26_091_128, "C", "G", "rs999000561")
    ]);
    let id = |i: usize| doc["facts"][i]["id"].as_str().unwrap_or_default().to_string();
    for (flag, after) in [("", vec![CHANGED]), ("sensitive", vec![]), ("adult_onset", vec![])] {
        let e = env().await?;
        let lucia = e.fam.profile("lucia");
        let mut c = e.db.pool.acquire().await?;
        let house = e.fam.household_id;
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "genome-facts.json", None).await?;
        let event: Uuid = sqlx::query_scalar(
            "with e as (insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, id, 999001, \
             'significance_changed', 'HFE', $2 = 'sensitive', $2 = 'adult_onset', false, '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', '2026-10-12', true, $3 from genome_dataset \
             where profile_id = $1 returning id) insert into genome_event_reader (event_id) select id from e returning event_id",
        )
        .bind(lucia)
        .bind(flag)
        .bind(id(1))
        .fetch_one(&mut *c)
        .await?;
        e.alert(event, !flag.is_empty()).await?;
        assert_eq!(e.alerts("lucia").await?, after, "{flag}: before");
        let gone = withdrawal::withdraw(&mut c, lucia, &id(0), "a made-up reason", None).await?;
        assert_eq!(e.alerts("lucia").await?, Vec::<String>::new(), "{flag}: withdrawn");
        let withheld: bool =
            sqlx::query_scalar("select bool_and((payload ->> 'withheld')::boolean) from review_item where ref_id = $1")
                .bind(event)
                .fetch_one(&mut *c)
                .await?;
        assert!(withheld, "{flag}: the stored words did not change");
        let withdrawn = gone["withdrawal_id"].as_str().unwrap_or_default().parse()?;
        withdrawal::restore(&mut c, lucia, &id(0), withdrawn, None).await?;
        assert_eq!(e.alerts("lucia").await?, after, "{flag}: restored");
    }
    Ok(())
}

/// The alert about a sensitive result of an adult stays as it was: it shows, without saying what changed.
#[tokio::test]
async fn an_adult_s_withheld_alert_still_shows() -> R {
    let e = env().await?;
    let alex = e.fam.profile("alex");
    let mut c = e.db.pool.acquire().await?;
    let (house, facts) = (e.fam.household_id, synthetic::alex_facts());
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &facts, &[], "genome-facts.json", None).await?;
    drop(c);
    e.alert(e.event("alex", "sensitive").await?, true).await?;
    assert_eq!(e.alerts("alex").await?, [WITHHELD]);
    e.switch("alex", true).await?;
    assert_eq!(e.alerts("alex").await?, [WITHHELD]);
    Ok(())
}

/// An alert of a sensitive result is stored whatever the switch says. After the switch goes on, each alert that was made
/// while it was off is there and open, once, with its id, its time and the neutral words it was made with. Somebody who
/// may review but not read the genome has the same alerts (#600).
#[tokio::test]
async fn an_alert_made_with_the_switch_off_is_there_after_it_goes_on() -> R {
    let e = env().await?;
    let alex = e.fam.profile("alex");
    let mut c = e.db.pool.acquire().await?;
    let (house, facts) = (e.fam.household_id, synthetic::alex_facts());
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &facts, &[], "genome-facts.json", None).await?;
    set_grant(&mut c, e.fam.user("sam"), alex, "caregiver", None, None, None).await?;
    drop(c);
    let (status, said) = e.app("sam", None, "/api/profiles/alex/genome").await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no right to the genome: {said}");

    // a release that says this of the APOE result, which is sensitive
    let release = async |day: &str, class: &str| -> R {
        let file = e._dir.path().join(format!("{day}.vcf"));
        std::fs::write(
            &file,
            format!(
                "##fileformat=VCFv4.1\n##fileDate=202610{day}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                 19\t44908684\t900050\tT\tC\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;CLNSIG={class};\
                 GENEINFO=APOE:348\n"
            ),
        )?;
        let done = clinvar::diff_release(&e.db.pool, &e.rt.blobs, &file).await?;
        assert!(
            done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()),
            "{done:?}"
        );
        Ok(())
    };
    // the open alerts that both readers have, and their number
    let alerts = async |what: &str| -> anyhow::Result<Vec<[Value; 3]>> {
        let uri = "/api/review?status=open&profile=alex&kind=genome_reinterpretation";
        let mut read = Vec::new();
        for who in ["alex", "sam"] {
            let (status, list) = e.app(who, None, uri).await?;
            assert_eq!(status, StatusCode::OK, "{what}, {who}: {list}");
            let items = list["items"].as_array().into_iter().flatten();
            let items: Vec<_> = items
                .map(|item| ["id", "created_at", "payload"].map(|key| item[key].clone()))
                .collect();
            let counted = list["open_by_kind"]["genome_reinterpretation"].as_u64().unwrap_or(0);
            assert_eq!(counted, items.len() as u64, "{what}, {who}: the count");
            for [_, _, payload] in &items {
                assert_eq!(payload["summary_en"], WITHHELD, "{what}, {who}");
            }
            read.push(items);
        }
        assert_eq!(read[0], read[1], "{what}: the two readers");
        Ok(read.swap_remove(0))
    };
    let switch = async |on: bool| e.set("/api/profiles/alex/sensitive", json!({"ui": on})).await;

    release("05", "Pathogenic").await?;
    let first = alerts("the switch is off").await?;
    assert_eq!(first.len(), 1, "{first:?}");
    switch(true).await?;
    assert_eq!(alerts("the switch goes on").await?, first);

    switch(false).await?;
    release("12", "Benign").await?;
    switch(true).await?;
    let both = alerts("the switch goes on again").await?;
    let days: BTreeMap<&str, &[Value; 3]> = both
        .iter()
        .map(|alert| (alert[2]["release_to"].as_str().unwrap_or_default(), alert))
        .collect();
    assert_eq!(both.len(), 2, "{both:?}");
    assert_eq!(days.get("2026-10-05"), Some(&&first[0]), "the first one as it was");
    assert!(days.contains_key("2026-10-12"), "{both:?}");
    Ok(())
}

/// The log of a minor shows no count and no id for a genome entry, and the log itself keeps them. An adult's
/// entries show everything.
#[tokio::test]
async fn the_log_of_a_child_shows_no_count_of_genome_results() -> R {
    let e = env().await?;
    let entry = |log: &[(String, Value)], at: usize, tool: &str| -> Value {
        let mut entries = log[at].1.as_array().into_iter().flatten();
        entries.rfind(|x| x["tool"] == tool).cloned().unwrap_or_default()
    };
    let page = "GET /api/profiles/{p}/genome";
    for (who, counts) in [("lucia", false), ("alex", true)] {
        e.old_entries(who, true).await?;
        let log = e.log(who).await?;
        let on_the_page = entry(&log, 0, page);
        let told = ["resource_ids", "src_ids", "rows_out", "bytes_out", "withheld"].map(|k| on_the_page[k].clone());
        let all = json!([3, 3, 3, 300, {"sensitive": 2, "minor_rule": 2}]);
        let none = json!([0, 0, null, null, null]);
        assert_eq!(json!(told), if counts { all } else { none }, "{who}: {on_the_page}");
        assert_eq!(on_the_page["resource_type"], "genome_finding");
        // an agent reads the numbers of its own entry, and for a child not those either
        let own = entry(&log, 2, "get_genome_findings");
        assert_eq!(own["actor_kind"], "token", "{who}: the entry is there: {own}");
        let told = json!([own["rows_out"], own["withheld"]]);
        let all = json!([3, {"sensitive": 2, "minor_rule": 2}]);
        assert_eq!(told, if counts { all } else { json!([null, null]) }, "{who}: {own}");
        // the entry of a person shows an agent no number, whoever it is about
        let of_a_person = entry(&log, 2, page);
        assert_eq!(of_a_person["via"], "ui", "{who}: {of_a_person}");
        assert_eq!(of_a_person["rows_out"], Value::Null, "{who}: {of_a_person}");
        // an entry about other data keeps its count, without what the rule kept back
        for at in [0, 2] {
            let labs = entry(&log, at, "get_labs");
            assert_eq!(labs["rows_out"], 4, "{who}: {labs}");
            assert_eq!(labs["withheld"]["by_scope"], json!(["notes"]), "{who}: {labs}");
            assert_eq!(labs["withheld"].get("minor_rule").is_some(), counts, "{who}: {labs}");
            assert_eq!(labs["withheld"].get("sensitive").is_some(), counts, "{who}: {labs}");
        }
        assert_eq!(
            entry(&log, 0, "get_labs")["src_ids"],
            if counts { 2 } else { 1 },
            "{who}"
        );
        // a source opened by its id can be the source of a hidden result
        for tool in ["get_source", "GET /api/sources"] {
            let opened = entry(&log, 0, tool);
            let told = json!([opened["src_ids"], opened["rows_out"]]);
            assert_eq!(
                told,
                if counts { json!([1, 4]) } else { json!([0, null]) },
                "{who}: {opened}"
            );
        }
    }
    let stored: Vec<(Option<i32>, i32)> = sqlx::query_as(
        "select rows_out, cardinality(resource_ids) from audit_event where resource_type = 'genome_finding'",
    )
    .fetch_all(&e.db.pool)
    .await?;
    assert_eq!(stored, [(Some(3), 3); 4]);
    Ok(())
}

/// Nothing says whether a deleted person was a minor, so an entry about them shows as a minor's does.
#[tokio::test]
async fn the_log_of_a_deleted_person_shows_no_count_of_genome_results() -> R {
    let e = env().await?;
    let entry = AuditEvent {
        actor_id: Some(e.fam.user("alex")),
        tool: Some("GET /api/profiles/{p}/genome".into()),
        profile_id: Some(Uuid::new_v4()),
        resource_type: Some("genome_finding".into()),
        resource_ids: Some(vec![hidden_id("APOE")]),
        rows_out: Some(1),
        ..AuditEvent::new("user", "ui", "read")
    };
    let mut c = e.db.pool.acquire().await?;
    write_audit(&mut c, &entry).await?;
    let (_, page) = e.app("alex", None, "/api/audit?limit=500").await?;
    let items = page["items"].as_array().into_iter().flatten();
    let about: Vec<&Value> = items.filter(|x| x["resource_type"] == "genome_finding").collect();
    assert_eq!(about.len(), 1, "{page}");
    assert_eq!(
        json!([about[0]["resource_ids"], about[0]["rows_out"]]),
        json!([[], null])
    );
    Ok(())
}

/// An agent opens a source by its id alone. Whether the minor rule applies follows the household's own age of
/// majority there too.
#[tokio::test]
async fn a_source_opened_by_its_id_follows_the_household_s_age_of_majority() -> R {
    let e = env().await?;
    e.child(false).await?;
    e.born("lucia", 17).await?;
    let found = e
        .tool("get_genome_findings", json!({"profile": "lucia", "gene": "TPMT"}))
        .await?;
    let mut ids = Vec::new();
    values_of(&found, "src", &mut ids);
    let id = ids.iter().find(|id| id.is_string()).cloned().unwrap_or_default();
    let rule = async || -> anyhow::Result<Value> {
        let source = e.tool("get_source", json!({"src_id": id})).await?;
        Ok(source["withheld"]["minor_rule"].clone())
    };
    assert_eq!(rule().await?, 1, "{found}");
    e.majority(16).await?;
    assert_eq!(rule().await?, 0, "{found}");
    Ok(())
}

/// The arguments of a stored entry name no genome source in the log of a child, on the page and in the archive: an
/// older entry can hold the id of a hidden result. An adult's log shows them as they are.
#[tokio::test]
async fn the_log_of_a_child_shows_no_genome_source_in_the_arguments() -> R {
    let e = env().await?;
    let stored = [
        // of a hidden result, of one that shows, and of neither
        ("get_source", "src_id=src_g_ab12cd34ef_k7m2p9qr"),
        ("get_source", "src_id=src_g_cd34ef56ab_p9qrk7m2"),
        ("get_source", "src_id=src_k7m2p9qr"),
        ("get_genome_findings", "gene=CFTR profile=lucia"),
        (
            "propose_note",
            "based_on=src_g_ab12cd34ef_k7m2p9qr,src_k7m2p9qr kind=journal",
        ),
        ("propose_note", "h:0123456789ab based_on=src_k7m2p9qr,src_gd_k7"),
    ];
    let of_a_child = json!([
        null,
        null,
        null,
        null,
        "based_on=src_k7m2p9qr kind=journal",
        "h:0123456789ab based_on=src_k7m2p9qr"
    ]);
    for (who, want) in [("lucia", of_a_child), ("alex", json!(stored.map(|(_, args)| args)))] {
        let mut c = e.db.pool.acquire().await?;
        for (tool, args) in stored {
            let entry = AuditEvent {
                actor_id: Some(e.fam.user("alex")),
                token_id: Some(e.token_id),
                tool: Some(tool.into()),
                profile_id: Some(e.fam.profile(who)),
                args_summary: Some(args.into()),
                ..AuditEvent::new("token", "mcp", "stored_before")
            };
            write_audit(&mut c, &entry).await?;
        }
        drop(c);
        let (_, page) = e
            .app("alex", None, &format!("/api/audit?limit=500&profile={who}"))
            .await?;
        let archive = e.archive(who).await?;
        let log = archive.iter().find(|(file, _)| file == "ownhealth/audit_event.ndjson");
        let log = log.map(|(_, rows)| rows.clone()).unwrap_or_default();
        for (place, rows) in [
            ("page", page["items"].as_array().cloned().unwrap_or_default()),
            ("archive", log),
        ] {
            let mut rows: Vec<&Value> = rows.iter().filter(|row| row["action"] == "stored_before").collect();
            rows.sort_by_key(|row| row["id"].as_i64());
            let shown: Vec<&Value> = rows.iter().map(|row| &row["args_summary"]).collect();
            assert_eq!(json!(shown), want, "{who}, the {place}");
        }
    }
    Ok(())
}

/// The source of a profile's own data says too that the minor rule applies to a child.
#[tokio::test]
async fn the_source_of_a_child_s_profile_says_that_the_rule_applies() -> R {
    let e = env().await?;
    let list = e.tool("list_profiles", json!({})).await?;
    let mut told = Vec::new();
    for profile in list["data"]["profiles"].as_array().into_iter().flatten() {
        let source = e.tool("get_source", json!({"src_id": profile["src"]})).await?;
        told.push(json!([profile["relationship"], source["withheld"]["minor_rule"]]));
    }
    told.sort_by_key(Value::to_string);
    assert_eq!(json!(told), json!([["child", 1], ["self", 0]]), "{list}");
    Ok(())
}

/// The archive of a child holds the entries of the page, those about a hidden result too: a missing one would tell of
/// that result. An entry that also names a record the guardian may not read stays out.
#[tokio::test]
async fn the_log_in_the_archive_of_a_child_misses_no_entry_about_a_hidden_result() -> R {
    use ownhealth_core::provenance::{SrcIn, create_src};

    let e = env().await?;
    e.child(true).await?;
    let (alex, lucia) = (e.fam.user("alex"), e.fam.profile("lucia"));
    let mut c = e.db.pool.acquire().await?;
    let mut sources: Vec<String> = Vec::new();
    for (gene, kept_back) in [("CFTR", true), ("TPMT", false)] {
        let source: String = sqlx::query_scalar(
            "select src_id from genome_finding where profile_id = $1 and gene = $2 \
             and (sensitive or adult_onset or carrier) = $3 order by src_id limit 1",
        )
        .bind(lucia)
        .bind(gene)
        .bind(kept_back)
        .fetch_one(&mut *c)
        .await?;
        sources.push(source);
    }
    let (hidden, shown) = (&sources[0], &sources[1]);
    let record = SrcIn {
        profile_id: Some(lucia),
        import_ref: Some("made-up".into()),
        ..SrcIn::new("fhir_import")
    };
    let closed = create_src(&mut c, &record).await?;
    sqlx::query(
        "insert into condition (profile_id, text, src_id, fhir, sensitivity) \
         values ($1, 'A made-up condition', $2, '{}', '{mental_health}')",
    )
    .bind(lucia)
    .bind(&closed)
    .execute(&mut *c)
    .await?;
    let mut reads = all_scopes();
    reads.remove("read:sensitive");
    set_grant(&mut c, alex, lucia, "guardian", Some(&reads), None, None).await?;
    for (tool, args) in [
        ("get_source", format!("src_id={hidden}")),
        ("get_source", format!("src_id={shown}")),
        (
            "propose_note",
            format!("based_on={hidden},{shown},src_k7m2p9qr kind=journal"),
        ),
        ("propose_note", format!("based_on={hidden} kind=journal")),
        ("propose_note", format!("based_on={hidden},{closed} kind=journal")),
    ] {
        let entry = AuditEvent {
            actor_id: Some(alex),
            token_id: Some(e.token_id),
            tool: Some(tool.into()),
            profile_id: Some(lucia),
            args_summary: Some(args),
            ..AuditEvent::new("token", "mcp", "stored_before")
        };
        write_audit(&mut c, &entry).await?;
    }
    drop(c);
    let stored = |rows: &[Value]| -> Vec<Value> {
        let mut rows: Vec<&Value> = rows.iter().filter(|row| row["action"] == "stored_before").collect();
        rows.sort_by_key(|row| row["id"].as_i64());
        rows.iter()
            .map(|row| json!([row["tool"], row["args_summary"]]))
            .collect()
    };
    let (_, page) = e.app("alex", None, "/api/audit?limit=500&profile=lucia").await?;
    let page = stored(page["items"].as_array().map(Vec::as_slice).unwrap_or_default());
    let want = json!([
        ["get_source", null],
        ["get_source", null],
        ["propose_note", "based_on=src_k7m2p9qr kind=journal"],
        ["propose_note", "kind=journal"],
        ["propose_note", format!("based_on={closed} kind=journal")]
    ]);
    assert_eq!(json!(page), want, "the page");
    let archive = e.archive("lucia").await?;
    let log = archive.iter().find(|(file, _)| file == "ownhealth/audit_event.ndjson");
    let log = stored(log.map(|(_, rows)| rows.as_slice()).unwrap_or_default());
    assert_eq!(log, page[..4], "the archive");
    Ok(())
}

/// The source of a person's own entry in the list of profiles says too whether the minor rule applies. The answer
/// still names the person by the handle of that list.
#[tokio::test]
async fn the_source_of_a_profile_says_whether_the_rule_applies() -> R {
    let e = env().await?;
    let listed = e.tool("list_profiles", json!({})).await?;
    let rows = listed["data"]["profiles"].as_array().cloned().unwrap_or_default();
    for (who, applies) in [("lucia", 1), ("alex", 0)] {
        let name: String = sqlx::query_scalar("select display_name from profile where id = $1")
            .bind(e.fam.profile(who))
            .fetch_one(&e.db.pool)
            .await?;
        let row = rows
            .iter()
            .find(|r| r["label"]["text"] == name)
            .cloned()
            .unwrap_or_default();
        assert!(row["src"].is_string(), "{who}: {listed}");
        let source = e.tool("get_source", json!({"src_id": row["src"]})).await?;
        assert_eq!(source["data"]["kind"], "profile_identity", "{source}");
        assert_eq!(source["withheld"]["minor_rule"], applies, "{who}: {source}");
        assert_eq!(source["profile"], row["profile"], "{who}: {source}");
    }
    Ok(())
}

/// The change of an alert was hidden later. Without another file with the change the guardians have nothing. With one,
/// their alert follows: it names that file and its change, in the list and by its id, in the filter and in the counts per
/// file, and it keeps its place and its words (#575, #600). The person's own alert stays as it was until its file is
/// retracted.
#[tokio::test]
async fn an_alert_whose_change_was_hidden_later_tells_only_of_the_one_that_shows() -> R {
    let e = env().await?;
    e.child(false).await?;
    let own = e.event("lucia", "").await?;
    let persons = e.alert(own, false).await?;
    let guardians = e.guardians_alert().await?;
    assert_eq!(e.alerts("lucia").await?, [CHANGED]);
    let stored = async |alert: Uuid| -> anyhow::Result<Value> {
        let row = sqlx::query_scalar("select to_jsonb(r) from review_item r where id = $1");
        Ok(row.bind(alert).fetch_one(&e.db.pool).await?)
    };
    let uri = format!("/api/review/{guardians}");
    let (_, mut ordinary) = e.app("alex", None, &uri).await?;
    let before = stored(persons).await?;
    let first: Uuid = sqlx::query_scalar("select document_id from review_item where id = $1")
        .bind(persons)
        .fetch_one(&e.db.pool)
        .await?;
    sqlx::query("update genome_event set sensitive = true where id = $1")
        .bind(own)
        .execute(&e.db.pool)
        .await?;
    e.settle("lucia").await?;
    assert_eq!(e.alerts("lucia").await?, Vec::<String>::new());
    assert_eq!(e.app("alex", None, &uri).await?.0, StatusCode::NOT_FOUND);

    // three more files have the change: one shows, one is kept back and older, and one is newer with the lowest id
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    let of_file = "with e as (insert into genome_event (id, created_at, profile_id, dataset_id, variation_id, kind, gene, \
         sensitive, adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
         select $3, e.created_at + $4, e.profile_id, d.id, e.variation_id, e.kind, e.gene, $5, false, false, e.old, \
         e.new, $6, e.release_to, true, (select f.fact_id from genome_finding f where f.dataset_id = d.id \
         and not (f.sensitive or f.adult_onset or f.carrier) order by f.fact_id limit 1) from genome_event e \
         join genome_dataset d on d.profile_id = e.profile_id and d.document_id = $2 where e.id = $1 returning id) \
         insert into genome_event_reader (event_id) select id from e";
    let mut files = Vec::new();
    for (name, id, hours, hidden, from) in [
        ("SECOND", 3, 1, false, "2026-09-07"),
        ("THIRD", 2, -48, true, "2026-08-03"),
        ("FOURTH", 1, 48, false, "2026-08-10"),
    ] {
        let mut doc = synthetic::lucia_facts();
        doc["subject"]["sample_id"] = json!(name);
        let mut c = e.db.pool.acquire().await?;
        let file = format!("{name}.json");
        let (file, _) = synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], &file, None).await?;
        sqlx::query(of_file)
            .bind(own)
            .bind(file)
            .bind(Uuid::from_u128(id))
            .bind(chrono::Duration::hours(hours))
            .bind(hidden)
            .bind(from)
            .execute(&mut *c)
            .await?;
        files.push(file);
    }
    let [second, third, fourth] = files[..] else {
        anyhow::bail!("{files:?}")
    };
    e.settle("lucia").await?;

    assert_eq!(e.alerts("lucia").await?, [CHANGED]);
    let (_, one) = e.app("alex", None, &uri).await?;
    let queue = "/api/review?status=open&profile=lucia";
    let (_, list) = e.app("alex", None, queue).await?;
    let items = list["items"].as_array().into_iter().flatten();
    let listed: Vec<&Value> = items.filter(|i| i["id"] == json!(guardians)).collect();
    assert_eq!(listed.len(), 1, "{list}");
    for item in [&one, listed[0]] {
        assert!(!item.to_string().contains(&own.to_string()), "{item}");
        assert_eq!(item["document_id"], json!(second), "the file: {item}");
        assert!(e.opens(&item["document_id"]).await?, "the file opens: {item}");
        let told = ["event_id", "withheld", "unconfirmed", "release_from", "release_to"].map(|k| &item["payload"][k]);
        let of_second = json!([Uuid::from_u128(3), false, false, "2026-09-07", "2026-10-12"]);
        assert_eq!(json!(told), of_second, "{item}");
    }
    // the rest of the answer is the one of before, with the same keys in the same order
    ordinary["payload"]["event_id"] = json!(Uuid::from_u128(3));
    ordinary["payload"]["release_from"] = json!("2026-09-07");
    ordinary["document_id"] = json!(second);
    assert_eq!(one.to_string(), ordinary.to_string(), "the text of the answer");

    for (document, open) in [(first, 0), (second, 1), (third, 0), (fourth, 0)] {
        let uri = format!("{queue}&document_id={document}");
        let (status, named) = e.app("alex", None, &uri).await?;
        assert_eq!(status, StatusCode::OK, "{named}");
        assert_eq!(named["items"].as_array().map(Vec::len), Some(open), "filter: {named}");
        let (_, files) = e.app("alex", None, "/api/profiles/lucia/documents").await?;
        let file = files["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["id"] == json!(document));
        assert_eq!(file.map(|f| &f["open_review"]), Some(&json!(open)), "count: {files}");
        let (_, alone) = e.app("alex", None, &format!("/api/documents/{document}")).await?;
        assert_eq!(alone["open_review"], json!(open), "count of the file alone: {alone}");
    }
    // the archive has the two changes that show, and nothing in it names the one that was hidden
    let archive = e.archive("lucia").await?;
    let changes = archive
        .iter()
        .filter(|(file, _)| file == "ownhealth/genome_event.ndjson");
    let mut changes: Vec<String> = changes
        .flat_map(|(_, rows)| rows)
        .map(|row| row["id"].to_string())
        .collect();
    changes.sort();
    let shown = [1, 3].map(|id| json!(Uuid::from_u128(id)).to_string());
    assert_eq!(changes, shown, "the changes in the archive");
    assert!(!format!("{archive:?}").contains(&own.to_string()));

    // the person's own alert tells of the first file all the time
    assert_eq!(stored(persons).await?, before);
    e.born("lucia", 30).await?;
    let (_, grown) = e.app("alex", None, &format!("/api/review/{persons}")).await?;
    assert_eq!(grown["payload"]["event_id"], json!(own), "of age: {grown}");
    e.born("lucia", 9).await?;

    // each file goes: the person's alert takes the oldest change of a file that stands, the guardians' one that shows
    let why = json!({"reason": "a made-up reason"});
    for (file, of_person, of_guardians) in [(first, 2, 3), (second, 2, 1)] {
        let uri = format!("/api/documents/{file}/retract");
        let (status, said) = e.app("alex", Some(why.clone()), &uri).await?;
        assert_eq!(status, StatusCode::OK, "{said}");
        for (alert, event) in [(persons, of_person), (guardians, of_guardians)] {
            let now = stored(alert).await?;
            assert_eq!(
                now["payload"]["event_id"],
                json!(Uuid::from_u128(event)),
                "moved: {now}"
            );
            assert_eq!(now["status"], "open", "moved: {now}");
        }
    }
    let inbox = e.inbox().await?;
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert_eq!(inbox[0][1], json!(fourth), "{inbox:?}");
    Ok(())
}

/// A made-up DPYD result at one of two variants. The minor rule keeps a `carrier` one back.
fn dpyd(category: &str, (pos, alleles): (i64, [&str; 2])) -> Value {
    let vrs = synthetic::vrs_id("chr1", pos, alleles[0], alleles[1]);
    let mut fact = hidden_call();
    let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
    fact["id"] = json!(fact_id(category, "DPYD", key));
    fact["category"] = json!(category);
    fact["gene"] = json!("DPYD");
    fact["variants"] = json!([{"chrom": "chr1", "pos": pos, "ref": alleles[0], "alt": alleles[1], "vrs_id": vrs,
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}]);
    if category == "carrier" {
        if let Some(own) = fact.as_object_mut() {
            own.shift_remove("value");
        }
        fact["evidence"]["clinvar_stars"] = json!(2);
        fact["condition"] = json!({"name": "A made-up condition", "inheritance": "AD"});
    }
    fact
}

/// What happens to a child whose one ClinVar record moves between the variant of a result that shows (`A`) and the
/// one of a hidden result (`B`).
#[derive(Clone, Copy, Debug)]
enum Then {
    Release(&'static str, &'static str),
    Away(&'static str),
    Back(&'static str),
}

const A: (i64, [&str; 2]) = (97_450_058, ["C", "T"]);
const B: (i64, [&str; 2]) = (97_515_787, ["A", "C"]);

impl Env {
    async fn then(&self, n: usize, step: Then, hidden: bool) -> R {
        let own = |name: &str| {
            if name == "A" {
                dpyd("pgx", A)
            } else {
                dpyd("carrier", B)
            }
        };
        let id = |name: &str| own(name)["id"].as_str().unwrap_or_default().to_string();
        let lucia = self.fam.profile("lucia");
        let mut c = self.db.pool.acquire().await?;
        match step {
            Then::Release(at, class) => {
                let (pos, [r, a]) = if at == "A" { A } else { B };
                let file = self._dir.path().join(format!("{n}.vcf"));
                std::fs::write(
                    &file,
                    format!(
                        "##fileformat=VCFv4.1\n##fileDate=202610{:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                         1\t{pos}\t900040\t{r}\t{a}\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,\
                         _no_conflicts;CLNSIG={class};GENEINFO=DPYD:1806\n",
                        n + 1
                    ),
                )?;
                let done = ownhealth_genome::clinvar::diff_release(&self.db.pool, &self.rt.blobs, &file).await?;
                anyhow::ensure!(done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()));
            }
            Then::Away(name) if name == "A" || hidden => {
                withdrawal::withdraw(&mut c, lucia, &id(name), "a made-up reason", None).await?;
            }
            Then::Back(name) if name == "A" || hidden => {
                let open: Uuid = sqlx::query_scalar(
                    "select id from genome_finding_withdrawal where fact_id = $1 and restored_at is null",
                )
                .bind(id(name))
                .fetch_one(&mut *c)
                .await?;
                withdrawal::restore(&mut c, lucia, &id(name), open, None).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The ids of the changes that the person reads when they are of age. The age is put back.
    async fn of_age_reads(&self) -> anyhow::Result<Vec<(Value, Value)>> {
        let lucia = self.fam.profile("lucia");
        let born: chrono::NaiveDate = sqlx::query_scalar("select birth_date from profile where id = $1")
            .bind(lucia)
            .fetch_one(&self.db.pool)
            .await?;
        self.born("lucia", 30).await?;
        let page = events(&self.rt, &self.guardian(), "lucia").await;
        sqlx::query("update profile set birth_date = $2 where id = $1")
            .bind(lucia)
            .bind(born)
            .execute(&self.db.pool)
            .await?;
        let page = page.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let read = |e: &Value| (e["id"].clone(), e["release_to"].clone());
        Ok(page["events"].as_array().into_iter().flatten().map(read).collect())
    }

    /// Every list that tells of a ClinVar change: the page, an agent, the inbox, the counts and the archive.
    async fn told(&self) -> anyhow::Result<Vec<(String, Value)>> {
        let page = events(&self.rt, &self.guardian(), "lucia").await;
        let mut out = vec![("page".to_string(), page.map_err(|e| anyhow::anyhow!("{e:?}"))?)];
        for view in ["events", "datasets"] {
            let args = json!({"profile": "lucia", "view": view});
            out.push((
                format!("agent {view}"),
                self.tool("list_genome_comparisons", args).await?,
            ));
        }
        // the hash of each call that asks for a next page: its cursor is sealed with a random number
        let mut sealed: Vec<String> = Vec::new();
        // the rule comes before a page is cut: the same pages of one row
        let (mut pages, mut args) = (Vec::new(), json!({"profile": "lucia", "view": "events", "limit": 1}));
        for _ in 0..20 {
            let page = self.tool("list_genome_comparisons", args.clone()).await?;
            if args.get("cursor").is_some() {
                sealed.push(
                    sqlx::query_scalar::<_, String>(
                        "select args_summary from audit_event where tool = 'list_genome_comparisons' order by id desc limit 1",
                    )
                    .fetch_one(&self.db.pool)
                    .await?,
                );
            }
            pages.push(json!([
                page["items"],
                page["data"]["items"],
                page["next_cursor"].is_null()
            ]));
            if page["next_cursor"].is_null() {
                break;
            }
            args["cursor"] = page["next_cursor"].clone();
        }
        out.push(("agent pages".into(), json!(pages)));
        let mut pages = Vec::new();
        for offset in 0..5 {
            let uri = format!("/api/review?status=open&profile=lucia&limit=1&offset={offset}");
            let (status, page) = self.app("alex", None, &uri).await?;
            assert_eq!(status, StatusCode::OK, "{page}");
            pages.push(page);
        }
        out.push(("inbox pages".into(), json!(pages)));
        let status = self.tool("get_health_status", json!({"profile": "lucia"})).await?;
        out.push(("agent status".into(), status["data"].clone()));
        for uri in ["/api/review?profile=lucia", "/api/profiles/lucia/documents", "/api/me"] {
            let (status, said) = self.app("alex", None, uri).await?;
            assert_eq!(status, StatusCode::OK, "{uri}: {said}");
            let said = match uri {
                "/api/me" => said["review_open"].clone(),
                "/api/profiles/lucia/documents" => {
                    let mut open = Vec::new();
                    values_of(&said, "open_review", &mut open);
                    json!(open)
                }
                _ => said,
            };
            out.push((uri.to_string(), said));
        }
        for (file, rows) in self.archive("lucia").await? {
            let mut rows = json!(rows);
            for row in rows.as_array_mut().into_iter().flatten() {
                if row["args_summary"]
                    .as_str()
                    .is_some_and(|a| sealed.iter().any(|s| s == a))
                {
                    row["args_summary"] = json!("a call with a cursor");
                }
            }
            out.push((format!("archive {file}"), rows));
        }
        Ok(out)
    }
}

/// The lines of one release by their words. The agent has them in the order of their ids, which are random.
fn in_one_order(lines: &mut [Value]) {
    for of_release in lines.chunk_by_mut(|a, b| a["release_to"] == b["release_to"]) {
        of_release.sort_by_cached_key(Value::to_string);
    }
}

/// `told` without what differs between two databases.
fn compared(told: &[(String, Value)]) -> Vec<(String, Value)> {
    let own = |(name, v): &(String, Value)| {
        let mut v = v.clone();
        if name.starts_with("archive ") {
            let mut rows: Vec<String> = v
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| stored_words(r.clone()).to_string())
                .collect();
            rows.sort();
            v = json!(rows);
        } else {
            v = stored_words(v);
        }
        if name == "agent events"
            && let Some(lines) = v.pointer_mut("/data/items").and_then(Value::as_array_mut)
        {
            in_one_order(lines);
        }
        if name == "agent pages"
            && let Some(pages) = v.as_array_mut()
        {
            // a page has one line, or none
            let mut places: Vec<&mut Value> = pages.iter_mut().filter_map(|page| page.pointer_mut("/1/0")).collect();
            let mut lines: Vec<Value> = places.iter_mut().map(|place| place.take()).collect();
            in_one_order(&mut lines);
            places.into_iter().zip(lines).for_each(|(place, line)| *place = line);
        }
        (name.clone(), v)
    };
    told.iter().map(own).collect()
}

/// Two children have the same result that shows, and one of them has a hidden one with the same ClinVar record. After
/// every release and withdrawal the guardians read the same everywhere, alerts and archive included (#600). Of age,
/// the person reads the change as the whole history tells it, and not a second time.
#[tokio::test]
async fn a_change_that_reads_in_two_ways_never_tells_a_guardian_of_the_other_one() -> R {
    use Then::{Away, Back, Release};
    let (plp, vus, blb) = ("Pathogenic", "Uncertain_significance", "Benign");
    // what the person reads of age, and the number of alerts: a downgrade alerts only when the class was shown, as before
    let histories: [(&str, Vec<Then>, &[&str], usize); 3] = [
        (
            "one upgrade",
            vec![
                Release("A", blb),
                Away("A"),
                Release("B", plp),
                Release("B", plp),
                Back("A"),
                Release("A", plp),
            ],
            &["upgraded_to_plp"],
            1,
        ),
        (
            "a downgrade after two withdrawals",
            vec![
                Release("B", plp),
                Away("B"),
                Release("B", blb),
                Away("A"),
                Release("A", vus),
                Back("A"),
                Back("B"),
                Release("A", vus),
            ],
            &["downgraded_from_plp"],
            1,
        ),
        (
            "two readings of one alert",
            vec![Release("B", blb), Release("A", plp)],
            &["upgraded_to_plp", "downgraded_from_plp"],
            1,
        ),
    ];
    for (what, steps, of_age, alerts) in histories {
        let (with, without) = (env().await?, env().await?);
        for (e, hidden) in [(&with, true), (&without, false)] {
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([dpyd("pgx", A)]);
            if hidden {
                doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
            }
            let mut c = e.db.pool.acquire().await?;
            let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
            synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
        }
        let ids = async |minor: bool| -> anyhow::Result<Vec<Uuid>> {
            Ok(
                sqlx::query_scalar("select event_id from genome_event_reader where minor = $1")
                    .bind(minor)
                    .fetch_all(&with.db.pool)
                    .await?,
            )
        };
        let names = |told: &[(String, Value)], ids: &[Uuid]| {
            let text = format!("{told:?}");
            ids.iter().any(|id| text.contains(&id.to_string()))
        };
        for (n, step) in steps.iter().enumerate() {
            with.then(n, *step, true).await?;
            without.then(n, *step, false).await?;
            let (seen, alone) = (with.told().await?, without.told().await?);
            for (a, b) in compared(&seen).iter().zip(&compared(&alone)) {
                assert_eq!(a, b, "{what}, after step {n}, {step:?}");
            }
            assert_eq!(seen.len(), alone.len());
            assert!(
                !names(&seen, &ids(false).await?),
                "{what}, after step {n}: the other reading"
            );
            let text = format!("{seen:?}");
            for table in ["clinvar_finding", "clinvar_alert"] {
                assert!(!text.contains(table), "{what}: a table of this rule, {table}");
            }
        }
        let (minor, grown) = (ids(true).await?, ids(false).await?);
        assert!(!minor.is_empty() && !grown.is_empty(), "{what}: two readings on file");

        with.born("lucia", 30).await?;
        let seen = with.told().await?;
        // the stored log keeps the ids that a guardian read at the time; no reader gets them, in no place
        let places: Vec<&String> = seen
            .iter()
            .filter(|one| names(&[(*one).clone()], &minor))
            .map(|(name, _)| name)
            .collect();
        assert!(places.is_empty(), "{what}: {places:?}");
        let (status, log) = with.app("alex", None, "/api/audit?limit=500&profile=lucia").await?;
        assert_eq!(status, StatusCode::OK, "{log}");
        assert!(
            !names(&[("the log page".into(), log.clone())], &minor),
            "{what}: the log page"
        );
        // the entries themselves are all there, and a version that can be opened keeps its id
        let kept: Vec<(i64, Vec<String>)> = sqlx::query_as(
            "select id, resource_ids from audit_event where profile_id = $1 and resource_type = 'genome_event' order by id desc",
        )
        .bind(with.fam.profile("lucia"))
        .fetch_all(&with.db.pool)
        .await?;
        let stored = |ids: &[Uuid]| {
            ids.iter()
                .any(|id| kept.iter().any(|(_, read)| read.contains(&id.to_string())))
        };
        assert!(
            stored(&minor) && stored(&grown),
            "{what}: the stored log has both versions"
        );
        let shown: Vec<(i64, Vec<String>)> = log["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["resource_type"] == "genome_event")
            .map(|entry| (entry["id"].as_i64().unwrap_or(0), entry["resource_ids"].clone()))
            .map(|(id, read)| Ok((id, serde_json::from_value(read)?)))
            .collect::<anyhow::Result<_>>()?;
        let expected: Vec<(i64, Vec<String>)> = kept
            .iter()
            .map(|(id, read)| {
                let open = |one: &&String| !minor.iter().any(|gone| gone.to_string() == **one);
                (*id, read.iter().filter(open).cloned().collect())
            })
            .collect();
        assert_eq!(shown, expected, "{what}: the log page");
        let kinds: Vec<&str> = seen[0].1["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert_eq!(kinds, of_age, "{what}, of age: {}", seen[0].1);
        assert_eq!(with.alerts("lucia").await?.len(), alerts, "{what}, alerts of age");
    }
    Ok(())
}

/// The rows of two answers that are not in both.
fn only_in_one(a: &(String, Value), b: &(String, Value)) -> Vec<String> {
    let rows = |v: &Value| -> Vec<String> {
        match v.as_array() {
            Some(rows) => rows.iter().map(Value::to_string).collect(),
            None => vec![v.to_string()],
        }
    };
    let (mut left, mut right) = (rows(&a.1), rows(&b.1));
    left.retain(|row| match right.iter().position(|other| other == row) {
        Some(at) => {
            right.remove(at);
            false
        }
        None => true,
    });
    let of = |side: &str, rows: Vec<String>| -> Vec<String> {
        rows.iter().map(|r| format!("{} {side}: {r}", a.0)).collect()
    };
    [of("first", left), of("second", right)].concat()
}

/// A release of day `day` with these rows: the variant, the record and its class.
fn weekly(dir: &std::path::Path, day: u32, rows: &[(&str, i64, &str)]) -> anyhow::Result<std::path::PathBuf> {
    let mut text =
        format!("##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n");
    for (at, vid, class) in rows {
        let (pos, [r, a]) = if *at == "A" { A } else { B };
        text.push_str(&format!(
            "1\t{pos}\t{vid}\t{r}\t{a}\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;CLNSIG={class};\
             GENEINFO=DPYD:1806\n"
        ));
    }
    let path = dir.join(format!("w{day}.vcf"));
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Leaves the changes, alerts and rows as migration 1929 leaves the ones of an older app: every alert is the person's.
const AS_THE_LAST_RELEASE: &str = "delete from clinvar_finding_state; delete from clinvar_finding_baseline; \
     delete from review_item r using clinvar_alert a where a.item_id = r.id and a.minor; \
     update clinvar_alert set for_a_minor = null; \
     delete from genome_event where id in (select event_id from genome_event_reader where minor); \
     delete from genome_event_reader";

/// Two children have the same result that shows, and one of them has a hidden one. An older app compared their genomes
/// last. The guardians read the same after the upgrade, after the first release, which starts the comparison anew, and
/// after the next one: the lists, the counts, the day of the start, the log and the archive. They cannot open or decide
/// an alert of the older app, and once the person is of age it is there as it was. So it is with and without a calls
/// file, and with a calls file of which the older app kept no row (#600).
#[tokio::test]
async fn an_upgrade_reads_the_same_with_and_without_a_hidden_result() -> R {
    let (one, two) = (900_040, 900_041);
    // the last release (`named` false) did not say whose a new line is
    let unnamed = "update genome_event set chrom = null, pos = null, ref_allele = null, alt_allele = null, \
                   fact_id = null, old = old - 'fact_id'";
    for (calls, rows, named, dismissed) in [
        (false, true, true, false),
        (false, true, false, true),
        (true, true, true, true),
        (true, false, false, false),
    ] {
        // the genome file does not say P/LP, so that is what the first release tells
        for (first, then, told) in [("Pathogenic", "Benign", [0, 1, 2]), ("Benign", "Pathogenic", [0, 0, 1])] {
            let what = format!("calls {calls}, rows {rows}, named {named}, dismissed {dismissed}, {first}");
            let mut read = Vec::new();
            for hidden in [true, false] {
                let e = env().await?;
                let mut doc = synthetic::lucia_facts();
                doc["facts"] = json!([dpyd("pgx", A)]);
                if hidden {
                    doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
                }
                let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
                let mut files = Vec::new();
                if calls {
                    let rows = [A, B].map(|(pos, [r, a])| synthetic::VcfRow::new("chr1", pos, r, a, "0/1"));
                    let name = format!("{sample}.vcf.gz");
                    files.push(("calls_vcf".to_string(), synthetic::write_vcf(&name, &rows, &sample)?));
                }
                let owner = ownhealth_core::blobs::BlobOwner::Reference;
                let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &files)?;
                let mut c = e.db.pool.acquire().await?;
                let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
                synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
                let used = weekly(e._dir.path(), 1, &[("A", one, "Pathogenic"), ("B", two, "Pathogenic")])?;
                ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &used).await?;
                sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&mut *c).await?;
                if !named {
                    sqlx::raw_sql(unnamed).execute(&mut *c).await?;
                }
                if !rows {
                    sqlx::raw_sql("delete from clinvar_carried").execute(&mut *c).await?;
                }
                if dismissed {
                    sqlx::raw_sql("update review_item set status = 'dismissed' where kind = 'genome_reinterpretation'")
                        .execute(&mut *c)
                        .await?;
                }
                // the alert of the result that shows
                let older: Uuid = sqlx::query_scalar(
                    "select r.id from review_item r join genome_event e on e.id = r.ref_id \
                     where e.variation_id = $1 and not (e.sensitive or e.adult_onset or e.carrier)",
                )
                .bind(one)
                .fetch_one(&mut *c)
                .await?;
                drop(c);
                let mut seen = vec![e.told().await?];
                for (day, class) in [(8, first), (15, then)] {
                    let next = weekly(e._dir.path(), day, &[("A", one, class), ("B", two, class)])?;
                    let done = ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &next).await?;
                    assert!(done.datasets.iter().all(|d| d.skipped.is_none()), "{what}: {done:?}");
                    seen.push(e.told().await?);
                }
                for (n, seen) in seen.iter().enumerate() {
                    let page = &seen[0].1;
                    let lines = page["events"].as_array().map_or(0, Vec::len);
                    assert_eq!(lines, told[n], "{what}, moment {n}: {page}");
                    let start = if n == 0 { Value::Null } else { json!("2026-10-08") };
                    assert_eq!(page["datasets"][0]["starts_release"], start, "{what}, moment {n}");
                    assert_eq!(page["datasets"][0]["starts_next"], n == 0, "{what}, moment {n}");
                    assert_eq!(page["datasets"][0]["state"], "compared", "{what}, moment {n}");
                    let agent = seen.iter().find(|(name, _)| name == "agent datasets").map(|(_, v)| v);
                    let agent = agent.map(|v| &v["data"]["items"][0]);
                    let agent = agent.map(|d| (d["starts_release"].clone(), d["starts_next"] == true));
                    assert_eq!(agent, Some((start, n == 0)), "{what}, moment {n}, an agent");
                }
                assert_eq!(
                    e.alerts("lucia").await?.len(),
                    told[2],
                    "{what}: each line has one alert"
                );
                let uri = format!("/api/review/{older}");
                let dismiss = Some(json!({"reason": "a made-up reason"}));
                for (post, uri) in [(None, uri.clone()), (dismiss, format!("{uri}/dismiss"))] {
                    let (status, said) = e.app("alex", post, &uri).await?;
                    assert_eq!(status, StatusCode::NOT_FOUND, "{what}, {uri}: {said}");
                }
                e.born("lucia", 30).await?;
                let (status, said) = e.app("alex", None, &uri).await?;
                assert_eq!(status, StatusCode::OK, "{what}, of age: {said}");
                let was = if dismissed { "dismissed" } else { "open" };
                assert_eq!(said["status"], was, "{what}, of age");
                read.push(seen);
            }
            for (n, (with, without)) in read[0].iter().zip(&read[1]).enumerate() {
                assert_eq!(with.len(), without.len());
                for (a, b) in compared(with).iter().zip(&compared(without)) {
                    assert_eq!(
                        only_in_one(a, b),
                        Vec::<String>::new(),
                        "{what}, moment {n}: the hidden result"
                    );
                }
            }
        }
    }
    Ok(())
}

/// A line of the last release has neither a place nor a result, and its record moved to the variant of another result. No
/// guardian reads it. The person of age has it all the time, except while its own result is withdrawn. Once a release has
/// the record at the result that shows, the guardian is told of that.
#[tokio::test]
async fn a_line_without_a_place_goes_with_its_own_result_everywhere() -> R {
    let steps = [
        ("the move", Then::Release("B", "Pathogenic")),
        ("the withdrawal", Then::Away("A")),
        ("the restore", Then::Back("A")),
        ("the next release", Then::Release("A", "Pathogenic")),
    ];
    let mut read = Vec::new();
    let mut of_age = Vec::new();
    for hidden in [true, false] {
        let e = env().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([dpyd("pgx", A)]);
        if hidden {
            doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
        }
        let (doc, attached) =
            synthetic::with_files(&doc, &e.rt.blobs, ownhealth_core::blobs::BlobOwner::Reference, &[])?;
        let mut c = e.db.pool.acquire().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
        e.then(0, Then::Release("A", "Pathogenic"), hidden).await?;
        sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&mut *c).await?;
        sqlx::query(
            "update genome_event set chrom = null, pos = null, ref_allele = null, alt_allele = null, fact_id = null",
        )
        .execute(&mut *c)
        .await?;
        drop(c);
        let mut seen = Vec::new();
        let mut own = Vec::new();
        for (n, (_, step)) in steps.iter().enumerate() {
            e.then(n + 1, *step, hidden).await?;
            seen.push(compared(&e.told().await?));
            let lines = e.of_age_reads().await?;
            own.push(lines.iter().filter(|(_, to)| *to == "2026-10-01").count());
        }
        read.push(seen);
        of_age.push(own);
    }
    let lines = |n: usize| {
        let mut to = Vec::new();
        values_of(&read[0][n][0].1, "release_to", &mut to);
        to
    };
    for (n, words) in [
        "after the move",
        "during the withdrawal",
        "after the restore",
        "after the next release",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(read[0][n].len(), read[1][n].len());
        let differ: Vec<String> = read[0][n]
            .iter()
            .zip(&read[1][n])
            .flat_map(|(a, b)| only_in_one(a, b))
            .collect();
        assert_eq!(differ, Vec::<String>::new(), "{words}");
    }
    assert_eq!(
        [lines(0), lines(1), lines(2), lines(3)],
        [vec![], vec![], vec![], vec![json!("2026-10-05")]],
        "what the guardian is told"
    );
    for own in of_age {
        assert_eq!(own, [1, 0, 1, 1], "the line of age");
    }
    Ok(())
}

/// A line names no result. Its record is cited by a result that shows and, in one child, by one that is kept back. Another
/// file has the second one in two copies, so it shows there, and the guardian withdraws it. The first file is retracted,
/// and the same bytes are uploaded again. The guardians of both children read the same after each step: the list, the
/// alert by its id, an agent and the archive, each looked at by itself.
#[tokio::test]
async fn a_withdrawal_of_a_result_that_shows_elsewhere_takes_no_line_away() -> R {
    let count = Regex::new(r#"(ownhealth/genome_finding_withdrawal\\*":)[0-9]+"#)?;
    let mut read = Vec::new();
    for hidden in [true, false] {
        let e = env().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        let mut shows = dpyd("pgx", A);
        shows["variants"][0]["clinvar_variation_id"] = json!(900_040);
        let mut other = dpyd("trait", A);
        if let Some(own) = other.as_object_mut() {
            own.shift_remove("value");
        }
        other["variants"][0]["clinvar_variation_id"] = json!(900_040);
        let mut twice = other.clone();
        twice["variants"][0]["genotype"] = json!({"call_state": "alt", "gt": "1/1", "zygosity": "hom"});
        let mut docs = [synthetic::lucia_facts(), synthetic::lucia_facts()];
        docs[0]["facts"] = if hidden { json!([shows, other]) } else { json!([shows]) };
        docs[1]["subject"]["sample_id"] = json!("FILE1");
        docs[1]["facts"] = json!([twice]);
        let mut files = Vec::new();
        for (n, doc) in docs.iter().enumerate() {
            let mut c = e.db.pool.acquire().await?;
            let name = format!("{n}.json");
            let (file, _) = synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, doc, &[], &name, None).await?;
            files.push(file);
        }
        let kept: Vec<bool> = sqlx::query_scalar(
            "select f.carrier from genome_finding f join genome_dataset d on d.id = f.dataset_id \
             where f.category = 'trait' order by (d.document_id = $1) desc",
        )
        .bind(files[0])
        .fetch_all(&e.db.pool)
        .await?;
        assert_eq!(kept, if hidden { vec![true, false] } else { vec![false] });
        let line: Uuid = sqlx::query_scalar(
            "with e as (insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted) select profile_id, id, 900040, 'upgraded_to_plp', \
             'DPYD', false, false, false, '{}', \
             '{\"class\": \"plp\", \"stars\": 1, \"significance\": \"Pathogenic\"}', '2026-09-28', '2026-10-01', \
             true from genome_dataset where document_id = $1 returning id) \
             insert into genome_event_reader (event_id) select id from e returning event_id",
        )
        .bind(files[0])
        .fetch_one(&e.db.pool)
        .await?;
        e.alert(line, false).await?;
        let alert = e.guardians_alert().await?;
        let mut seen = Vec::new();
        for step in ["withdrawn", "retracted", "uploaded again"] {
            match step {
                "withdrawn" => {
                    let id = other["id"].as_str().unwrap_or_default();
                    let uri = format!("/api/profiles/lucia/genome/findings/{id}/withdraw");
                    let (status, said) = e.app("alex", Some(json!({"reason": "made up"})), &uri).await?;
                    assert_eq!(status, StatusCode::OK, "{said}");
                }
                "retracted" => {
                    let uri = format!("/api/documents/{}/retract", files[0]);
                    let (status, said) = e.app("alex", Some(json!({"reason": "made up"})), &uri).await?;
                    assert_eq!(status, StatusCode::OK, "{said}");
                }
                _ => {
                    let mut c = e.db.pool.acquire().await?;
                    let blobs = &e.rt.blobs;
                    let (file, summary) =
                        synthetic::seed_genome(&mut c, blobs, house, lucia, &docs[0], &[], "0.json", None).await?;
                    assert_eq!(file, files[0], "the same bytes");
                    assert_eq!(summary.accepted, 0);
                    assert_eq!(summary.reasons.get("duplicate_facts_file"), Some(&1));
                }
            }
            let what = format!("{step}, hidden {hidden}");
            let mut told = e.told().await?;
            let has = |v: &Value| v.to_string().contains("2026-10-01");
            let page = &told[0].1["events"];
            assert_eq!(has(page), step != "retracted", "{what}, the list: {page}");
            let agent = told.iter().find(|(name, _)| name == "agent events").map(|(_, v)| v);
            assert_eq!(agent.is_some_and(has), step != "retracted", "{what}, an agent");
            let archive = told.iter().find(|(name, _)| name.contains("genome_event."));
            assert!(archive.is_some_and(|(_, v)| has(v)), "{what}, the archive");
            let (status, said) = e.app("alex", None, &format!("/api/review/{alert}")).await?;
            assert_eq!(status, StatusCode::OK, "{what}, the alert by its id: {said}");
            told.push(("the alert by its id".into(), said));
            // the withdrawal itself has a test of its own (#598)
            told.retain(|(name, _)| !name.contains("genome_finding_withdrawal"));
            for (_, v) in told.iter_mut().filter(|(name, _)| name.contains("export-manifest")) {
                *v = serde_json::from_str(&count.replace_all(&v.to_string(), "${1}0"))?;
            }
            seen.push((step, compared(&told)));
        }
        read.push(seen);
    }
    for ((step, with), (_, without)) in read[0].iter().zip(&read[1]) {
        assert_eq!(with.len(), without.len(), "{step}");
        let differ: Vec<String> = with.iter().zip(without).flat_map(|(a, b)| only_in_one(a, b)).collect();
        assert_eq!(differ, Vec::<String>::new(), "{step}");
    }
    Ok(())
}

/// The calls VCF has a variant that no finding that shows names. A guardian reads a change only of a finding that shows,
/// so the guardians of two children read the same everywhere, whatever else the genome has. Of age, the person reads the
/// change of the raw calls too.
#[tokio::test]
async fn a_guardian_reads_no_change_that_only_the_raw_calls_bring() -> R {
    const RAW: (i64, [&str; 2]) = (1_000_600, ["C", "T"]);
    const OWN: (i64, [&str; 2]) = (1_000_700, ["C", "T"]);
    let fact = |(pos, alleles): (i64, [&str; 2]), gene: &str| {
        let mut fact = dpyd("carrier", (pos, alleles));
        let vrs = synthetic::vrs_id("chr3", pos, alleles[0], alleles[1]);
        fact["id"] = json!(fact_id("monogenic_pathogenic", gene, &vrs));
        fact["category"] = json!("monogenic_pathogenic");
        fact["gene"] = json!(gene);
        fact["variants"][0]["chrom"] = json!("chr3");
        fact["variants"][0]["vrs_id"] = json!(vrs);
        fact
    };
    // the file has the finding of OWN as pathogenic, so its first release is no change
    for (changed, shows, of_age) in [(RAW, 0, 3), (OWN, 2, 2)] {
        let (with, without) = (env().await?, env().await?);
        for (e, hidden) in [(&with, true), (&without, false)] {
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([fact(OWN, "SYNTH3")]);
            if hidden {
                doc["facts"] = json!([fact(OWN, "SYNTH3"), fact(RAW, "DPYD")]);
            }
            let calls = [RAW, OWN].map(|(pos, [r, a])| synthetic::VcfRow::new("chr3", pos, r, a, "0/1"));
            let files = [(
                "calls_vcf".to_string(),
                synthetic::write_vcf("LR-01.vcf.gz", &calls, "LR-01")?,
            )];
            let owner = ownhealth_core::blobs::BlobOwner::Reference;
            let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &files)?;
            let mut c = e.db.pool.acquire().await?;
            let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
            synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
        }
        for (n, class) in ["Pathogenic", "Uncertain_significance", "Pathogenic"]
            .into_iter()
            .enumerate()
        {
            for e in [&with, &without] {
                let (pos, [r, a]) = changed;
                let file = e._dir.path().join(format!("{n}.vcf"));
                std::fs::write(
                    &file,
                    format!(
                        "##fileformat=VCFv4.1\n##fileDate=202610{:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                         3\t{pos}\t900040\t{r}\t{a}\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,\
                         _no_conflicts;CLNSIG={class};GENEINFO=SYNTH3:1\n",
                        n + 1
                    ),
                )?;
                let done = ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &file).await?;
                anyhow::ensure!(done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()));
            }
            let (seen, alone) = (with.told().await?, without.told().await?);
            for (a, b) in compared(&seen).iter().zip(&compared(&alone)) {
                assert_eq!(a, b, "{changed:?}, after release {n}");
            }
            assert_eq!(seen.len(), alone.len());
            let shown = seen[0].1["events"].as_array().map_or(0, Vec::len);
            assert_eq!(shown, if n == 0 { 0 } else { n.min(shows) }, "{changed:?}, {n}");
        }
        let alerts = without.alerts("lucia").await?.len();
        assert_eq!(alerts, shows, "{changed:?}: alerts");
        without.born("lucia", 30).await?;
        assert_eq!(without.alerts("lucia").await?.len(), of_age, "{changed:?}: of age");
        let page = without.told().await?;
        assert_eq!(
            page[0].1["events"].as_array().map_or(0, Vec::len),
            of_age,
            "{changed:?}: of age"
        );
    }
    Ok(())
}

/// The guardians of two children read the log, and so does an agent. One child has a hidden result. The log is the same,
/// also with the entries of a time when the person counted as of age and the other version was read (#600).
#[tokio::test]
async fn the_log_of_a_guardian_never_tells_that_a_change_has_two_versions() -> R {
    let mut logs = Vec::new();
    for hidden in [true, false] {
        let e = env().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([dpyd("pgx", A)]);
        if hidden {
            doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
        }
        let mut c = e.db.pool.acquire().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
        e.then(0, Then::Release("B", "Benign"), hidden).await?;
        e.then(1, Then::Release("A", "Pathogenic"), hidden).await?;
        for years in [10, 30, 10] {
            e.born("lucia", years).await?;
            let page = events(&e.rt, &e.guardian(), "lucia").await;
            page.map_err(|e| anyhow::anyhow!("{e:?}"))?;
            e.tool("list_genome_comparisons", json!({"profile": "lucia", "view": "events"}))
                .await?;
        }
        let versions: i64 = sqlx::query_scalar(
            "select count(distinct one) from audit_event, unnest(resource_ids) one where resource_type = 'genome_event'",
        )
        .fetch_one(&e.db.pool)
        .await?;
        assert_eq!(
            versions,
            if hidden { 3 } else { 1 },
            "the stored log names every version that was read"
        );
        logs.push(e.log("lucia").await?);
    }
    assert_eq!(logs[0], logs[1]);
    Ok(())
}

/// A guardian dismisses the alert of a change that reads in two ways. The person, once they are of age, has an alert of
/// their own, open, and a later comparison raises no second one. The one of the guardians stays dismissed, and nobody
/// but the guardians of a minor opens it (#600).
#[tokio::test]
async fn the_person_has_an_alert_of_their_own_after_the_guardians_dismissed_theirs() -> R {
    let e = env().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
    let mut c = e.db.pool.acquire().await?;
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
    e.then(0, Then::Release("B", "Uncertain_significance"), true).await?;
    e.then(1, Then::Release("A", "Pathogenic"), true).await?;
    let open = async || -> anyhow::Result<Vec<Value>> {
        let uri = "/api/review?status=open&profile=lucia&kind=genome_reinterpretation";
        let (_, list) = e.app("alex", None, uri).await?;
        Ok(list["items"].as_array().cloned().unwrap_or_default())
    };
    let first = open().await?;
    assert_eq!(first.len(), 1, "{first:?}");
    let id = first[0]["id"].as_str().unwrap_or_default();
    let why = json!({"reason": "a made-up reason"});
    let (status, said) = e.app("alex", Some(why), &format!("/api/review/{id}/dismiss")).await?;
    assert_eq!(status, StatusCode::OK, "{said}");
    e.born("lucia", 30).await?;
    let own = open().await?;
    assert_eq!(
        own.len(),
        1,
        "nobody was shown the class that went down before it: {own:?}"
    );
    assert_ne!(own[0]["id"], first[0]["id"]);
    assert_eq!(own[0]["payload"]["release_to"], "2026-10-02");
    let uri = format!("/api/review/{id}");
    assert_eq!(e.app("alex", None, &uri).await?.0, StatusCode::NOT_FOUND, "of age");
    e.then(2, Then::Release("A", "Pathogenic"), true).await?;
    assert_eq!(open().await?, own, "after another release");
    e.born("lucia", 10).await?;
    assert_eq!(open().await?, Vec::<Value>::new(), "a minor again");
    let (status, one) = e.app("alex", None, &uri).await?;
    assert_eq!((status, &one["status"]), (StatusCode::OK, &json!("dismissed")), "{one}");
    Ok(())
}

/// The last release showed a finding that this version keeps back, and told the guardian of it in a line that names
/// neither the finding nor its place. After the start-up check no finding that shows supports the line, so the guardian
/// reads it nowhere, as if the finding was not there. The person of age still has it. So it is too when the finding names the
/// record and a finding that shows stands at the same variant: the one that is kept back is no support, and the check gives
/// the line its flag.
#[tokio::test]
async fn an_older_line_of_a_finding_that_is_now_kept_back_is_not_read() -> R {
    for cites in [false, true] {
        let mut read = Vec::new();
        for hidden in [true, false] {
            let e = env().await?;
            let (chrom, at) = if cites {
                ("chr1", A)
            } else {
                ("chr3", (1_000_600, ["C", "T"]))
            };
            let vrs = synthetic::vrs_id(chrom, at.0, at.1[0], at.1[1]);
            let mut other = dpyd("carrier", at);
            other["id"] = json!(fact_id("monogenic_pathogenic", "DPYD", &vrs));
            other["category"] = json!("monogenic_pathogenic");
            other["condition"]["inheritance"] = json!("AR");
            other["variants"][0]["chrom"] = json!(chrom);
            if cites {
                other["variants"][0]["clinvar_variation_id"] = json!(900_040);
            }
            other["variants"][0]["vrs_id"] = json!(vrs);
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([dpyd("pgx", A)]);
            if hidden {
                doc["facts"] = json!([dpyd("pgx", A), other]);
            }
            let owner = ownhealth_core::blobs::BlobOwner::Reference;
            let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &[])?;
            let mut c = e.db.pool.acquire().await?;
            let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
            synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
            let mut line = None;
            if hidden {
                let id = other["id"].as_str().unwrap_or_default();
                // the last release had no such rule
                let shown = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "begin; set local session_replication_role = replica; \
                 update genome_finding set carrier = false, sensitive = false where fact_id = '{id}'; commit"
                )));
                shown.execute(&mut *c).await?;
                let event: Uuid = sqlx::query_scalar(
                "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
                 carrier, old, new, release_from, release_to, alerted) select profile_id, id, 900040, \
                 'upgraded_to_plp', 'SYNTH3', false, false, false, '{\"in_previous_release\": false}', \
                 '{\"class\": \"plp\", \"stars\": 2, \"significance\": \"Pathogenic\"}', '2026-09-28', \
                 '2026-10-01', true from genome_dataset where profile_id = $1 returning id",
            )
            .bind(lucia)
            .fetch_one(&mut *c)
            .await?;
                e.alert(event, false).await?;
                line = Some(event);
            }
            drop(c);
            let raised = ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
            assert_eq!(raised, usize::from(hidden), "the start-up check");
            if let Some(line) = line {
                let flags: bool =
                    sqlx::query_scalar("select sensitive or adult_onset or carrier from genome_event where id = $1")
                        .bind(line)
                        .fetch_one(&e.db.pool)
                        .await?;
                assert_eq!(flags, cites, "only the record ties the line to its finding");
            }
            read.push(compared(&e.told().await?));
            // last, because each read is a row in the log
            if let Some(line) = line {
                let of_age = e.of_age_reads().await?;
                assert!(of_age.iter().any(|(id, _)| *id == json!(line)), "of age: {of_age:?}");
            }
        }
        let differ: Vec<String> = read[0]
            .iter()
            .zip(&read[1])
            .flat_map(|(a, b)| only_in_one(a, b))
            .collect();
        assert_eq!(differ, Vec::<String>::new(), "the older line, record cited {cites}");
    }
    Ok(())
}

/// A line of the last release names neither its finding nor its place. No guardian reads it. It is not deleted: the line
/// and its alert stay on file as they were, and the person of age reads the line all the time, also when the next release
/// has the record elsewhere or no more. The guardians read the same with and without a hidden finding.
#[tokio::test]
async fn an_older_line_without_a_place_stays_on_file() -> R {
    let (one, two) = (900_040, 900_041);
    let rows = "select jsonb_build_array(to_jsonb(e) - '{chrom,pos,ref_allele,alt_allele}'::text[], to_jsonb(r)) \
                from genome_event e join review_item r on r.ref_id = e.id where e.variation_id = $1 \
                and e.release_to = '2026-10-01'";
    for (calls, moved, dismissed) in [(true, false, false), (true, true, true), (false, false, true)] {
        let what = format!("calls {calls}, moved {moved}, dismissed {dismissed}");
        let mut read = Vec::new();
        for hidden in [true, false] {
            let e = env().await?;
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([dpyd("pgx", A)]);
            if hidden {
                doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
            }
            let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
            let mut files = Vec::new();
            if calls {
                let rows = [A, B].map(|(pos, [r, a])| synthetic::VcfRow::new("chr1", pos, r, a, "0/1"));
                let name = format!("{sample}.vcf.gz");
                files.push(("calls_vcf".to_string(), synthetic::write_vcf(&name, &rows, &sample)?));
            }
            let owner = ownhealth_core::blobs::BlobOwner::Reference;
            let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &files)?;
            let mut c = e.db.pool.acquire().await?;
            let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
            synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
            let used = weekly(e._dir.path(), 1, &[("A", one, "Pathogenic"), ("B", two, "Benign")])?;
            ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &used).await?;
            sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&mut *c).await?;
            sqlx::raw_sql(
                "update genome_event set chrom = null, pos = null, ref_allele = null, alt_allele = null, fact_id = null, \
                 old = old - 'fact_id'; \
                 update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null",
            )
            .execute(&mut *c)
            .await?;
            if dismissed {
                sqlx::query("update review_item set status = 'dismissed' where kind = 'genome_reinterpretation'")
                    .execute(&mut *c)
                    .await?;
            }
            drop(c);
            let was: Vec<Value> = sqlx::query_scalar(rows).bind(one).fetch_all(&e.db.pool).await?;
            assert_eq!(was.len(), 1, "{what}: one line with one alert");
            let next = weekly(e._dir.path(), 8, &[("B", if moved { one } else { two }, "Benign")])?;
            let mut seen = Vec::new();
            for moment in ["after the upgrade", "after the comparison"] {
                if moment == "after the comparison" {
                    let done = ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &next).await?;
                    assert!(
                        done.datasets.iter().all(|d| d.skipped.is_none()),
                        "{what}, {moment}: {done:?}"
                    );
                }
                let of_age = e.of_age_reads().await?;
                assert!(
                    of_age.iter().any(|(id, _)| *id == was[0][0]["id"]),
                    "{what}, {moment}: the person of age reads the line"
                );
                let told = e.told().await?;
                assert_eq!(told[0].1["events"], json!([]), "{what}, {moment}: the guardian");
                let now: Vec<Value> = sqlx::query_scalar(rows).bind(one).fetch_all(&e.db.pool).await?;
                assert_eq!(now, was, "{what}, {moment}: the line and its alert on file");
                seen.push((moment, compared(&told)));
            }
            read.push(seen);
        }
        for ((moment, with), (_, without)) in read[0].iter().zip(&read[1]) {
            assert_eq!(with.len(), without.len());
            let differ: Vec<String> = with.iter().zip(without).flat_map(|(a, b)| only_in_one(a, b)).collect();
            assert_eq!(differ, Vec::<String>::new(), "{what}, {moment}: the hidden finding");
        }
    }
    Ok(())
}

/// The last release told of a new record in a line that names no finding. One child has a second finding at the variant,
/// which the last release showed and this version keeps back, and which names the record. The guardians of both read the
/// same: not that line after the start-up check, and one new alert of the finding that shows after the first comparison.
#[tokio::test]
async fn the_start_tells_the_same_whatever_is_kept_back_since() -> R {
    let one = 900_040;
    let mut read = Vec::new();
    for hidden in [true, false] {
        let e = env().await?;
        let vrs = synthetic::vrs_id("chr1", A.0, A.1[0], A.1[1]);
        let mut other = dpyd("carrier", A);
        other["id"] = json!(fact_id("monogenic_pathogenic", "DPYD", &vrs));
        other["category"] = json!("monogenic_pathogenic");
        other["condition"]["inheritance"] = json!("AR");
        other["variants"][0]["clinvar_variation_id"] = json!(one);
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([dpyd("pgx", A)]);
        if hidden {
            doc["facts"] = json!([dpyd("pgx", A), other]);
        }
        let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
        let rows = [synthetic::VcfRow::new("chr1", A.0, A.1[0], A.1[1], "0/1")];
        let calls = synthetic::write_vcf(&format!("{sample}.vcf.gz"), &rows, &sample)?;
        let owner = ownhealth_core::blobs::BlobOwner::Reference;
        let files = [("calls_vcf".to_string(), calls)];
        let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &files)?;
        let mut c = e.db.pool.acquire().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
        sqlx::raw_sql(
            "begin; set local session_replication_role = replica; \
             update genome_finding set carrier = false, sensitive = false; \
             update genome_dataset set clinvar_compared = '2026-10-01', clinvar_state = 'compared'; \
             insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars) \
             select id, '2026-10-01', 900040, 'DPYD', 'Pathogenic', 1 from genome_dataset; commit",
        )
        .execute(&mut *c)
        .await?;
        let line: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted) select profile_id, id, 900040, 'upgraded_to_plp', \
             'DPYD', false, false, false, '{\"in_previous_release\": false}', \
             '{\"class\": \"plp\", \"stars\": 1, \"significance\": \"Pathogenic\"}', '2026-09-28', '2026-10-01', \
             true from genome_dataset returning id",
        )
        .fetch_one(&mut *c)
        .await?;
        e.alert(line, false).await?;
        drop(c);
        let raised = ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
        assert_eq!(raised, usize::from(hidden), "the start-up check");
        let mut seen = vec![e.told().await?];
        let next = weekly(e._dir.path(), 8, &[("A", one, "Pathogenic")])?;
        let done = ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &next).await?;
        assert!(done.datasets.iter().all(|d| d.skipped.is_none()), "{done:?}");
        seen.push(e.told().await?);
        let lines = |n: usize| seen[n][0].1["events"].as_array().map_or(0, Vec::len);
        let flag: bool =
            sqlx::query_scalar("select sensitive or adult_onset or carrier from genome_event where id = $1")
                .bind(line)
                .fetch_one(&e.db.pool)
                .await?;
        // the second finding names the record, so the line has its flag
        assert_eq!((lines(0), lines(1), flag), (0, 1, hidden), "second finding {hidden}");
        assert_eq!(seen[1][0].1["events"][0]["release_to"], "2026-10-08");
        assert_eq!(e.alerts("lucia").await?.len(), 1, "second finding {hidden}");
        read.push(seen.iter().map(|told| compared(told)).collect::<Vec<_>>());
    }
    for (n, moment) in ["after the start-up check", "after the comparison"].iter().enumerate() {
        let differ: Vec<String> = read[0][n]
            .iter()
            .zip(&read[1][n])
            .flat_map(|(a, b)| only_in_one(a, b))
            .collect();
        assert_eq!(differ, Vec::<String>::new(), "{moment}");
    }
    Ok(())
}

impl Env {
    /// Import a genome file of the sample for Lucia. A newer file of the same sample replaces the one before.
    async fn genome_file(&self, sample: &str, facts: Value) -> anyhow::Result<Uuid> {
        let mut doc = synthetic::lucia_facts();
        doc["subject"]["sample_id"] = json!(sample);
        doc["facts"] = facts;
        let (house, lucia) = (self.fam.household_id, self.fam.profile("lucia"));
        let mut c = self.db.pool.acquire().await?;
        let (file, _) = synthetic::seed_genome(&mut c, &self.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
        Ok(file)
    }

    /// Compare the genome files with a release that has one record at both variants, with this class.
    async fn weekly(&self, day: u32, class: &str) -> R {
        let release = weekly(self._dir.path(), day, &[("A", 900_040, class), ("B", 900_040, class)])?;
        let done = ownhealth_genome::clinvar::diff_release(&self.db.pool, &self.rt.blobs, &release).await?;
        assert!(done.datasets.iter().all(|d| d.error.is_none()), "{done:?}");
        Ok(())
    }

    /// Whether the guardian can open the page of this file.
    async fn opens(&self, file: &Value) -> anyhow::Result<bool> {
        let uri = format!("/api/documents/{}", file.as_str().unwrap_or_default());
        let (status, said) = self.app("alex", None, &uri).await?;
        Ok(status == StatusCode::OK && said["id"] == *file)
    }

    /// The ClinVar alerts in the inbox: what each says, its file, which opens, and its day.
    async fn inbox(&self) -> anyhow::Result<Vec<[Value; 3]>> {
        let uri = "/api/review?status=open&profile=lucia&kind=genome_reinterpretation";
        let (status, list) = self.app("alex", None, uri).await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        let mut alerts = Vec::new();
        for item in list["items"].as_array().into_iter().flatten() {
            assert!(self.opens(&item["document_id"]).await?, "the file opens: {item}");
            alerts.push(["payload", "document_id", "created_at"].map(|key| item[key].clone()));
        }
        Ok(alerts)
    }
}

/// The result at `A` as a newer file of the same sample has it.
fn newer() -> Value {
    let mut fact = dpyd("pgx", A);
    fact["summary"] = json!("A newer made-up summary.");
    json!([fact])
}

/// Two children have the same change in their second genome file. The person's own alert of one of them was raised for
/// another result, which is in the first file. The guardians' alert stays when its file is replaced by a newer one: the inbox, the counts, the lists,
/// the history and the archive are the same for both, before that, after it and after the next check. It stays too when
/// the newer file is retracted, as the file that it names is not. That file opens at every moment (#600).
#[tokio::test]
async fn an_alert_stays_when_its_file_is_replaced_by_a_newer_one() -> R {
    let mut read = Vec::new();
    for other_result in [true, false] {
        let e = env().await?;
        let mut facts = synthetic::lucia_facts()["facts"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        facts.retain(|f| f["gene"] == "TPMT");
        facts.extend(other_result.then(|| dpyd("carrier", B)));
        let first = e.genome_file("FIRST", json!(facts)).await?;
        let second = e.genome_file("SECOND", json!([dpyd("pgx", A)])).await?;
        e.weekly(1, "Benign").await?;
        e.weekly(8, "Pathogenic").await?;
        let raised: Option<Uuid> = sqlx::query_scalar(
            "select d.document_id from review_item r join genome_event e on e.id = r.ref_id \
             join genome_dataset d on d.id = e.dataset_id join clinvar_alert a on a.item_id = r.id and not a.minor",
        )
        .fetch_one(&e.db.pool)
        .await?;
        let what = format!("another result {other_result}");
        assert_eq!(raised, Some(if other_result { first } else { second }), "{what}");
        let alert = e.inbox().await?;
        assert_eq!(e.alerts("lucia").await?, [CHANGED], "{what}");
        assert!(
            alert.iter().all(|[_, file, _]| *file == json!(second)),
            "{what}: {alert:?}"
        );
        let mut seen = vec![e.told().await?];
        let newest = e.genome_file("SECOND", newer()).await?;
        assert_eq!(e.inbox().await?, alert, "{what}, replaced");
        seen.push(e.told().await?);
        // the newer file is compared with the release that the other one had
        e.weekly(8, "Pathogenic").await?;
        assert_eq!(e.inbox().await?, alert, "{what}, compared");
        seen.push(e.told().await?);
        let why = json!({"reason": "a made-up reason"});
        let (status, said) = e
            .app("alex", Some(why), &format!("/api/documents/{newest}/retract"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(e.inbox().await?, alert, "{what}, retracted");
        seen.push(e.told().await?);
        let lines = seen
            .iter()
            .map(|told| told[0].1["events"].as_array().map_or(0, Vec::len));
        assert_eq!(lines.collect::<Vec<_>>(), [1, 1, 2, 1], "{what}: the list");
        read.push(seen);
    }
    for (n, (one, other)) in read[0].iter().zip(&read[1]).enumerate() {
        assert_eq!(one.len(), other.len());
        for (a, b) in compared(one).iter().zip(&compared(other)) {
            let differ = only_in_one(a, b);
            assert!(
                differ.is_empty(),
                "moment {n}: the same for both\n{}",
                differ.join("\n")
            );
        }
    }
    Ok(())
}

/// A person of age has an alert that shows through their second genome file. It stays when that file is replaced by a
/// newer one, and so does the older alert of the first file (#600).
#[tokio::test]
async fn an_alert_of_a_person_of_age_stays_when_its_file_is_replaced_by_a_newer_one() -> R {
    let e = env().await?;
    e.born("lucia", 30).await?;
    e.genome_file("FIRST", json!([dpyd("pgx", A)])).await?;
    e.weekly(1, "Pathogenic").await?;
    sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&e.db.pool).await?;
    let second = e.genome_file("SECOND", json!([dpyd("pgx", A)])).await?;
    e.weekly(8, "Pathogenic").await?;
    let alerts = e.inbox().await?;
    assert_eq!(alerts.len(), 2, "{alerts:?}");
    assert!(alerts.iter().any(|[_, file, _]| *file == json!(second)), "{alerts:?}");
    e.genome_file("SECOND", newer()).await?;
    assert_eq!(e.inbox().await?, alerts, "replaced");
    assert_eq!(e.alerts("lucia").await?.len(), 2);
    Ok(())
}

impl Env {
    /// Import these genome files, each with the results that both children have and maybe one more, and compare them with
    /// two releases: the record of that result gets a higher class in the second one. With `shown_at_first`, an older
    /// version of the app stored the hidden result as one that shows, and the next start of the app keeps it back.
    async fn files_with_a_change(
        &self,
        files: &[(&str, Option<Value>)],
        shown_at_first: bool,
    ) -> anyhow::Result<Vec<Uuid>> {
        let mut stored = Vec::new();
        for (sample, result) in files {
            let mut facts = synthetic::lucia_facts()["facts"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            facts.retain(|f| f["gene"] == "TPMT");
            facts.extend(result.clone());
            stored.push(self.genome_file(sample, json!(facts)).await?);
        }
        if shown_at_first {
            // the older version had no such rule, and no trigger that keeps the flag
            sqlx::raw_sql(
                "begin; set local session_replication_role = replica; update genome_finding set carrier = false; commit",
            )
            .execute(&self.db.pool)
            .await?;
        }
        self.weekly(1, "Benign").await?;
        self.weekly(8, "Pathogenic").await?;
        if shown_at_first {
            let first = files.iter().position(|(_, result)| result.is_some()).map(|n| stored[n]);
            let (_, _, file) = self.alert_of(true).await?;
            assert_eq!(file, first, "the alert of the guardians before the next start");
            ownhealth_genome::ingest::recheck_stored_flags(&self.db.pool).await?;
        }
        Ok(stored)
    }

    /// The one alert on file of the guardians, or of the person: its id, its state and its file.
    async fn alert_of(&self, guardians: bool) -> anyhow::Result<(Uuid, String, Option<Uuid>)> {
        let sql = "select r.id, r.status, r.document_id from clinvar_alert a join review_item r on r.id = a.item_id \
                   where a.minor = $1";
        let alerts: Vec<(Uuid, String, Option<Uuid>)> =
            sqlx::query_as(sql).bind(guardians).fetch_all(&self.db.pool).await?;
        let [alert] = <[_; 1]>::try_from(alerts).map_err(|all| anyhow::anyhow!("not one alert: {all:?}"))?;
        Ok(alert)
    }

    /// A guardian, or the person of age, retracts a file in the app. The answer of the app.
    async fn retract(&self, file: Uuid) -> anyhow::Result<Value> {
        let why = json!({"reason": "a made-up reason"});
        let uri = format!("/api/documents/{file}/retract");
        let (status, said) = self.app("alex", Some(why), &uri).await?;
        assert_eq!(status, StatusCode::OK, "{said}");
        Ok(said)
    }

    /// The item with this id, as the app shows it.
    async fn item(&self, id: Uuid) -> anyhow::Result<Value> {
        let (status, item) = self.app("alex", None, &format!("/api/review/{id}")).await?;
        assert_eq!(status, StatusCode::OK, "{item}");
        Ok(item)
    }

    /// All items of the person that the app lists, decided ones too: without a status it lists the open ones only.
    async fn history(&self) -> anyhow::Result<Value> {
        let (status, list) = self.app("alex", None, "/api/review?status=&profile=lucia").await?;
        assert_eq!(status, StatusCode::OK, "{list}");
        Ok(list)
    }

    /// The states of all ClinVar alerts that the app lists, decided ones too.
    async fn listed(&self) -> anyhow::Result<Vec<Value>> {
        let list = self.history().await?;
        let items = list["items"].as_array().into_iter().flatten();
        let alerts = items.filter(|item| item["kind"] == "genome_reinterpretation");
        Ok(alerts.map(|item| item["status"].clone()).collect())
    }

    /// The history, and how many open items each of these files has, in this order: in the list of files, on its own page
    /// and in the filter of the inbox.
    async fn history_and_counts(&self, files: &[Uuid]) -> anyhow::Result<Vec<(String, Value)>> {
        let ask = async |uri: String| -> anyhow::Result<Value> {
            let (status, said) = self.app("alex", None, &uri).await?;
            assert_eq!(status, StatusCode::OK, "{uri}: {said}");
            Ok(said)
        };
        let list = ask("/api/profiles/lucia/documents".into()).await?;
        let mut counts = Vec::new();
        for file in files {
            let items = list["items"].as_array().into_iter().flatten();
            let row: Vec<&Value> = items.filter(|f| f["id"] == json!(file)).collect();
            assert_eq!(row.len(), 1, "the file is in the list: {list}");
            let alone = ask(format!("/api/documents/{file}")).await?;
            let named = ask(format!("/api/review?status=open&profile=lucia&document_id={file}")).await?;
            let named = named["items"].as_array().map(Vec::len);
            counts.push(json!([row[0]["open_review"], alone["open_review"], named]));
        }
        Ok(vec![
            ("the history".into(), self.history().await?),
            // in an object, because a list is compared without its order
            ("the open items of each file".into(), json!({"files": counts})),
        ])
    }

    /// The genome file of the change that this item tells of.
    async fn file_of_change(&self, item: &Value) -> anyhow::Result<Value> {
        let sql =
            "select d.document_id from genome_event e join genome_dataset d on d.id = e.dataset_id where e.id = $1";
        let event: Uuid = serde_json::from_value(item["payload"]["event_id"].clone())?;
        let file: Option<Uuid> = sqlx::query_scalar(sql).bind(event).fetch_one(&self.db.pool).await?;
        Ok(json!(file))
    }
}

/// A result at `B` that the minor rule keeps back. An adult gets no alert when it loses its class, as with every result
/// that the page shows only on request, so it has one alert: the one of its higher class.
fn kept_back() -> Value {
    let mut fact = dpyd("carrier", B);
    fact["hidden_by_default"] = json!(true);
    fact
}

/// Each moment of two children reads the same.
fn the_same_for_both(read: &[Vec<Vec<(String, Value)>>], what: &str) -> R {
    let [with, without] = read else {
        anyhow::bail!("{what}: two children")
    };
    assert_eq!(with.len(), without.len(), "{what}");
    for (n, (one, other)) in with.iter().zip(without).enumerate() {
        assert_eq!(one.len(), other.len(), "{what}, moment {n}");
        let differ: Vec<String> = compared(one)
            .iter()
            .zip(&compared(other))
            .flat_map(|(a, b)| only_in_one(a, b))
            .collect();
        assert!(differ.is_empty(), "{what}, moment {n}\n{}", differ.join("\n"));
    }
    Ok(())
}

/// Two children have a genome file with a change that shows. One of them has a second file with the same change, kept
/// back from the start, or since the next start of the app. A guardian retracts the file that shows. For both children
/// the alert is dismissed because the document is retracted, and the answer, the inbox, the counts, the lists, the
/// history, the log and the archive are the same (#597). The person's own alert goes on with the second file, and shows
/// once they are of age.
#[tokio::test]
async fn a_retracted_file_closes_its_alert_beside_a_file_that_is_kept_back() -> R {
    for (shown_at_first, hidden_first) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("shown at first {shown_at_first}, the hidden one is the older file {hidden_first}");
        let (mut read, mut archives) = (Vec::new(), Vec::new());
        for hidden in [true, false] {
            let what = format!("{what}, hidden {hidden}");
            let e = env().await?;
            let shows = ("SHOWS", Some(dpyd("pgx", A)));
            let second = ("SECOND", hidden.then(kept_back));
            let files = if hidden_first { [second, shows] } else { [shows, second] };
            let files = e.files_with_a_change(&files, shown_at_first && hidden).await?;
            let (first, second) = if hidden_first {
                (files[1], files[0])
            } else {
                (files[0], files[1])
            };
            let (alert, state, file) = e.alert_of(true).await?;
            assert_eq!((state.as_str(), file), ("open", Some(first)), "{what}: before");
            let open = e.item(alert).await?;
            assert_eq!(e.alerts("lucia").await?, [CHANGED], "{what}");
            let mut seen = vec![e.told().await?];

            let said = e.retract(first).await?;
            assert_eq!(e.alerts("lucia").await?, Vec::<String>::new(), "{what}: no open alert");
            assert_eq!(e.listed().await?, ["dismissed"], "{what}: the history");
            let closed = e.item(alert).await?;
            assert_eq!(closed["status"], "dismissed", "{what}: {closed}");
            assert_eq!(closed["decision_reason"], "document retracted", "{what}: {closed}");
            assert_eq!(closed["decided_by"], json!(e.fam.user("alex")), "{what}: {closed}");
            for key in ["payload", "document_id", "created_at"] {
                assert_eq!(closed[key], open[key], "{what}: {key} stays");
            }
            assert!(!closed.to_string().contains(&second.to_string()), "{what}: {closed}");
            assert_eq!(e.file_of_change(&closed).await?, json!(first), "{what}: the change");
            seen.push(e.told().await?);
            seen.push(e.history_and_counts(&[first, second]).await?);
            seen.push(vec![("the answer".into(), said), ("the item".into(), closed)]);
            seen.push(e.log("lucia").await?);
            read.push(seen);
            // the rows of the archive that name each other
            let lines = whole(&e.zip("lucia").await?, true)?;
            archives.push(("archive".to_string(), json!(lines)));

            // of age, the person has the alert of the file that stands, and none of the guardians
            let (own, state, file) = e.alert_of(false).await?;
            let expected = if hidden { ("open", second) } else { ("dismissed", first) };
            assert_eq!((state.as_str(), file), (expected.0, Some(expected.1)), "{what}: stored");
            e.born("lucia", 30).await?;
            assert_eq!(e.listed().await?, [expected.0], "{what}: of age");
            assert_eq!(e.item(own).await?["document_id"], json!(expected.1), "{what}: of age");
            let inbox = e.inbox().await?;
            let inbox: Vec<&Value> = inbox.iter().map(|[_, file, _]| file).collect();
            let open: Vec<Value> = hidden.then(|| json!(second)).into_iter().collect();
            assert_eq!(inbox, open.iter().collect::<Vec<_>>(), "{what}: the inbox of age");
            let uri = format!("/api/review/{alert}");
            assert_eq!(e.app("alex", None, &uri).await?.0, StatusCode::NOT_FOUND, "{what}");
        }
        the_same_for_both(&read, &what)?;
        let differ = only_in_one(&archives[0], &archives[1]);
        assert!(differ.is_empty(), "{what}, linked\n{}", differ.join("\n"));
    }
    Ok(())
}

/// A third file has the change too, and it shows. The alert of the guardians moves there, past the file that is kept
/// back: it is the same alert, open, with its day and its words. When the third file is retracted too, the alert is
/// dismissed. One child has the file that is kept back and the other one does not, and all reads the same (#597).
#[tokio::test]
async fn an_alert_moves_past_a_file_that_is_kept_back_to_one_that_shows() -> R {
    let mut read = Vec::new();
    for hidden in [true, false] {
        let what = format!("hidden {hidden}");
        let e = env().await?;
        let files = [
            ("FIRST", Some(dpyd("pgx", A))),
            ("SECOND", hidden.then(kept_back)),
            ("THIRD", Some(dpyd("pgx", A))),
        ];
        let files = e.files_with_a_change(&files, false).await?;
        let [first, second, third] = files[..] else {
            anyhow::bail!("{files:?}")
        };
        let (alert, state, file) = e.alert_of(true).await?;
        assert_eq!((state.as_str(), file), ("open", Some(first)), "{what}: before");
        let before = e.item(alert).await?;
        let mut seen = vec![e.told().await?];

        let said = e.retract(first).await?;
        let moved = e.item(alert).await?;
        assert_eq!(moved["document_id"], json!(third), "{what}: {moved}");
        for key in ["status", "created_at", "decided_by", "decision_reason"] {
            assert_eq!(moved[key], before[key], "{what}: {key} stays");
        }
        for key in ["summary", "withheld", "unconfirmed", "release_from", "release_to"] {
            assert_eq!(moved["payload"][key], before["payload"][key], "{what}: {key} stays");
        }
        assert_eq!(e.file_of_change(&moved).await?, json!(third), "{what}: the change");
        let inbox = e.inbox().await?;
        let inbox: Vec<&Value> = inbox.iter().map(|[_, file, _]| file).collect();
        assert_eq!(inbox, [&json!(third)], "{what}: the inbox");
        assert_eq!(e.listed().await?, ["open"], "{what}: nothing is dismissed");
        seen.push(e.told().await?);
        seen.push(e.history_and_counts(&files).await?);
        seen.push(vec![("the answer".into(), said), ("the item".into(), moved)]);

        let said = e.retract(third).await?;
        let closed = e.item(alert).await?;
        assert_eq!(closed["status"], "dismissed", "{what}: {closed}");
        assert_eq!(closed["decision_reason"], "document retracted", "{what}: {closed}");
        assert_eq!(e.listed().await?, ["dismissed"], "{what}: the history");
        seen.push(e.told().await?);
        seen.push(e.history_and_counts(&files).await?);
        seen.push(vec![("the answer".into(), said), ("the item".into(), closed)]);
        read.push(seen);

        let (_, state, file) = e.alert_of(false).await?;
        let expected = if hidden { ("open", second) } else { ("dismissed", third) };
        let expected = (expected.0, Some(expected.1));
        assert_eq!((state.as_str(), file), expected, "{what}: the person's");
    }
    the_same_for_both(&read, "a third file")
}

/// A guardian retracts the second file, which has a change that is kept back, or no change at all. The alert of the file
/// that shows stays as it is, and the answer, the lists, the log and the archive are the same for both children (#597).
/// The person's own alert of the retracted file moves to the file that stands.
#[tokio::test]
async fn retracting_a_file_that_is_kept_back_tells_nothing() -> R {
    let mut read = Vec::new();
    for hidden in [true, false] {
        let what = format!("hidden {hidden}");
        let e = env().await?;
        let files = [("SECOND", hidden.then(kept_back)), ("SHOWS", Some(dpyd("pgx", A)))];
        let files = e.files_with_a_change(&files, false).await?;
        let (second, shows) = (files[0], files[1]);
        let (alert, ..) = e.alert_of(true).await?;
        let (own, _, file) = e.alert_of(false).await?;
        assert_eq!(file, Some(if hidden { second } else { shows }), "{what}: the person's");
        let before = e.item(alert).await?;
        assert_eq!(before["document_id"], json!(shows), "{what}: {before}");

        let said = e.retract(second).await?;
        assert_eq!(e.item(alert).await?, before, "{what}: the alert stays");
        assert_eq!(e.listed().await?, ["open"], "{what}: nothing is dismissed");
        let persons = e.alert_of(false).await?;
        assert_eq!(persons, (own, "open".to_string(), Some(shows)), "{what}: the person's");
        read.push(vec![
            e.told().await?,
            vec![("the answer".to_string(), said)],
            e.history_and_counts(&[shows, second]).await?,
            e.log("lucia").await?,
        ]);
    }
    the_same_for_both(&read, "the second file")
}

/// A person of age has two files with the change, and no rule keeps one back. They retract the file of their alert: the
/// alert moves to the other file, as before (#597). It is the same one, open, and nothing is dismissed. When the other
/// file is retracted too, it is dismissed.
#[tokio::test]
async fn the_alert_of_a_person_of_age_moves_to_their_other_file() -> R {
    let e = env().await?;
    e.born("lucia", 30).await?;
    let files = [("FIRST", Some(dpyd("pgx", A))), ("SECOND", Some(kept_back()))];
    let files = e.files_with_a_change(&files, false).await?;
    let (first, second) = (files[0], files[1]);
    let (alert, state, file) = e.alert_of(false).await?;
    assert_eq!((state.as_str(), file), ("open", Some(first)), "before");
    let day = e.item(alert).await?["created_at"].clone();

    e.retract(first).await?;
    let moved = e.item(alert).await?;
    assert_eq!(moved["status"], "open", "{moved}");
    assert_eq!(moved["document_id"], json!(second), "{moved}");
    assert_eq!(moved["created_at"], day, "{moved}");
    assert_eq!(e.file_of_change(&moved).await?, json!(second), "{moved}");
    assert_eq!(e.listed().await?, ["open"], "nothing is dismissed");
    assert_eq!(e.inbox().await?.len(), 1, "the inbox");

    e.retract(second).await?;
    let closed = e.item(alert).await?;
    assert_eq!(closed["status"], "dismissed", "{closed}");
    assert_eq!(closed["decision_reason"], "document retracted", "{closed}");
    assert_eq!(e.listed().await?, ["dismissed"], "the history");
    Ok(())
}

/// A person counts as of age, then the household's age of majority goes up and they are a minor, and then they are of
/// age again. Each reader has the change and its alert at once. The person of age has the present class of the result
/// too. DPYD is a gene of the carrier panel, so a guardian gets no class there (#600).
#[tokio::test]
async fn of_age_minor_and_of_age_again_loses_nothing() -> R {
    let e = env().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
    let mut c = e.db.pool.acquire().await?;
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
    e.then(0, Then::Release("B", "Pathogenic"), true).await?;
    sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&mut *c).await?;
    e.born("lucia", 17).await?;
    e.household_says(16).await?;
    e.then(1, Then::Release("A", "Pathogenic"), true).await?;
    // a result that names its record says the class that the record has now
    sqlx::raw_sql(
        "begin; set local session_replication_role = replica; \
         update genome_finding set fact = jsonb_set(fact, '{variants,0,clinvar_variation_id}', '900040') \
         where category = 'pgx'; commit",
    )
    .execute(&mut *c)
    .await?;
    drop(c);
    let day = json!("2026-10-02");
    // of age, all results together tell nothing new, so the first news is the one of the guardians
    for (step, (years, told)) in [(16, vec![]), (18, vec![&day]), (16, vec![&day]), (18, vec![&day])]
        .into_iter()
        .enumerate()
    {
        e.household_says(years).await?;
        let what = format!("step {step}, of age at {years}");
        let page = events(&e.rt, &e.guardian(), "lucia").await;
        let page = page.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let lines = page["events"].as_array().into_iter().flatten();
        let lines: Vec<&Value> = lines.map(|line| &line["release_to"]).collect();
        assert_eq!(lines, told, "{what}: {page}");
        let alerts = e.inbox().await?;
        let alerts: Vec<&Value> = alerts.iter().map(|[payload, ..]| &payload["release_to"]).collect();
        assert_eq!(alerts, told, "{what}: the alerts");
        let found = e.tool("get_genome_findings", json!({"profile": "lucia"})).await?;
        let mut now = Vec::new();
        values_of(&found, "clinvar_now", &mut now);
        now.retain(|class| !class.is_null());
        now.dedup();
        let class = (years == 16).then(|| json!({"class": "plp", "stars": 2, "release": day}));
        assert_eq!(now, Vec::from_iter(class), "{what}: {found}");
    }
    Ok(())
}

/// A minor with a login of their own is a reader as their guardians are: the same changes and the same alert. Of age,
/// they have the person's own alert (#600).
#[tokio::test]
async fn a_minor_with_a_login_of_their_own_reads_as_their_guardians() -> R {
    let mut e = env().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
    let mut c = e.db.pool.acquire().await?;
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
    let login = create_user(&mut c, house, "Lucía Rivera", "es", None).await?;
    sqlx::query("update profile set user_id = $2 where id = $1")
        .bind(lucia)
        .bind(login)
        .execute(&mut *c)
        .await?;
    set_grant(&mut c, login, lucia, "owner", None, None, None).await?;
    drop(c);
    e.fam.users.insert("lucia".into(), login);
    e.then(0, Then::Release("B", "Benign"), true).await?;
    e.then(1, Then::Release("A", "Pathogenic"), true).await?;
    let read = async |who: &str| -> anyhow::Result<[Vec<Value>; 2]> {
        let mut read = [vec![], vec![]];
        for (ids, (uri, key)) in read.iter_mut().zip([
            ("/api/profiles/lucia/genome/events", "events"),
            (
                "/api/review?status=open&profile=lucia&kind=genome_reinterpretation",
                "items",
            ),
        ]) {
            let (status, said) = e.app(who, None, uri).await?;
            assert_eq!(status, StatusCode::OK, "{who}: {said}");
            let rows = said[key].as_array().into_iter().flatten();
            ids.extend(rows.map(|row| row["id"].clone()));
        }
        Ok(read)
    };
    let minor = read("lucia").await?;
    assert_eq!(minor, read("alex").await?, "a minor reads what the guardian reads");
    assert_eq!(minor[1], [json!(e.guardians_alert().await?)], "the guardians' alert");
    e.born("lucia", 30).await?;
    let grown = read("lucia").await?;
    assert_eq!((minor[0].len(), grown[0].len()), (1, 2), "the changes");
    assert_eq!(grown[1].len(), 1, "of age: {grown:?}");
    assert_ne!(grown[1], minor[1], "of age, the alert of their own");
    Ok(())
}

/// Who may decide about alerts but not read the genome, as a caregiver, and an agent without that right, are not told that
/// a child's older alerts are not shown: it would say that there is a genome file. The state is the one in which a reader
/// with the right is told: an older app compared the file, the check is off, and no release was compared since (#600).
///
/// Compared, with a genome file and without one: the whole refusal, its status and its body. The rest that these two
/// read, such as the number of open items, can differ for other reasons, so there only the two fields that tell of the
/// start are looked for. No answer has them.
#[tokio::test]
async fn a_reader_without_the_right_is_not_told_that_older_alerts_are_not_shown() -> R {
    let changes = "/api/profiles/lucia/genome/events";
    let told = |said: &Value| {
        let mut told = Vec::new();
        for field in ["starts_next", "starts_release"] {
            values_of(said, field, &mut told);
        }
        told.retain(|v| !v.is_null());
        told
    };
    let mut refused = Vec::new();
    for file in [true, false] {
        let mut e = env().await?;
        let lucia = e.fam.profile("lucia");
        let mut c = e.db.pool.acquire().await?;
        if file {
            e.genome_file("LR-01", json!([dpyd("pgx", A)])).await?;
            e.weekly(1, "Pathogenic").await?;
            sqlx::raw_sql(AS_THE_LAST_RELEASE).execute(&mut *c).await?;
        }
        sqlx::query("update source set enabled = false where kind = 'clinvar'")
            .execute(&mut *c)
            .await?;
        set_grant(&mut c, e.fam.user("sam"), lucia, "caregiver", None, None, None).await?;
        let token = create_token(
            &mut c,
            &TokenIn {
                user_id: e.fam.user("alex"),
                label: "an agent without the genome",
                profile_ids: vec![lucia],
                scopes: all_scopes()
                    .into_iter()
                    .filter(|s| !s.starts_with("read:genome"))
                    .collect(),
                default_profile: None,
                days: 90,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?;
        drop(c);

        // with the right: the line is there when there is a file
        let line = if file { vec![json!(true)] } else { vec![] };
        let (status, said) = e.app("alex", None, changes).await?;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!(said["weekly"], false, "the check is off: {said}");
        assert_eq!(told(&said), line, "a guardian: {said}");
        let said = e.tool("list_genome_comparisons", json!({"profile": "lucia"})).await?;
        assert_eq!(told(&said), line, "an agent with the right: {said}");

        // without it: a refusal, on the page and for the agent
        e.token = token.plaintext;
        let mut own = Vec::new();
        for uri in [changes, "/api/profiles/lucia/genome"] {
            let (status, said) = e.app("sam", None, uri).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "a caregiver, {uri}: {said}");
            own.push((uri, said));
        }
        for view in ["datasets", "events"] {
            let name = "list_genome_comparisons";
            let call = json!({"name": name, "arguments": {"profile": "lucia", "view": view}});
            let said = e.agent("tools/call", name, call).await?["result"].take();
            assert_eq!(said["isError"], true, "an agent, {view}: {said}");
            assert_eq!(said["structuredContent"]["code"], "scope_missing", "{view}: {said}");
            own.push((view, said));
        }
        refused.push(own);

        // what they do read
        for uri in [
            "/api/review?profile=lucia",
            "/api/profiles/lucia/dashboard",
            "/api/profiles/lucia/documents",
            "/api/me",
        ] {
            let (status, said) = e.app("sam", None, uri).await?;
            assert_eq!(status, StatusCode::OK, "a caregiver, {uri}: {said}");
            assert_eq!(told(&said), Vec::<Value>::new(), "a caregiver, {uri}: {said}");
        }
        let said = e.tool("get_health_status", json!({"profile": "lucia"})).await?;
        assert_eq!(told(&said), Vec::<Value>::new(), "an agent: {said}");
    }
    assert_eq!(refused[0], refused[1], "with a genome file and without one");
    Ok(())
}

/// Every line of an archive, with what this archive says of an id, a hash or a time in its place. So two archives can be
/// compared whole, with the rows that name each other, although no id is the same in both. One line that differs changes
/// the word of each id in it, and so other lines. Not `linked`, every id reads "own", and only that line differs.
fn whole(files: &BTreeMap<String, Vec<u8>>, linked: bool) -> anyhow::Result<Vec<String>> {
    let own = Regex::new(
        "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9-]{10}T[0-9:.]{8,}(Z|[+-][0-9:]{5})|[0-9a-f]{64}|\
         h:[0-9a-f]{12}|src[_-]((g[_-][0-9a-f]{10}|gd)[_-])?[0-9a-z]{8}\\b|\"id\": ?[0-9]+",
    )?;
    // FHIR has a source id with hyphens, and a time with the last zeros that the stored rows leave out
    let same = |id: &str| match chrono::DateTime::parse_from_rfc3339(id) {
        Ok(time) => time.to_utc().to_rfc3339(),
        Err(_) if id.starts_with("src-") => id.replace('-', "_"),
        Err(_) => id.to_string(),
    };
    // a time ends without its zeros, so the size of a file can differ by a few characters
    let size = Regex::new("\"bytes\": ?[0-9]+")?;
    let mut lines = Vec::new();
    for (name, body) in files {
        let body = String::from_utf8_lossy(body).into_owned();
        lines.extend(body.lines().map(|l| format!("{name}: {}", size.replace_all(l, "size"))));
    }
    let mut says: HashMap<String, String> = HashMap::new();
    let named = |line: &str, says: &HashMap<String, String>| {
        let said = own.replace_all(line, |m: &Captures<'_>| {
            says.get(&same(&m[0])).cloned().unwrap_or_else(|| "own".to_string())
        });
        said.into_owned()
    };
    // first by the lines that it stands in, then by the lines of the ids beside it
    let rounds = if linked { 3 } else { 0 };
    for _ in 0..rounds {
        let mut places: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for line in &lines {
            let text = named(line, &says);
            for (n, id) in own.find_iter(line).enumerate() {
                places
                    .entry(same(id.as_str()))
                    .or_default()
                    .push(format!("{n} in {text}"));
            }
        }
        says = places
            .into_iter()
            .map(|(id, mut places)| {
                places.sort();
                (id, sha256_hex(places.join("\n").as_bytes()))
            })
            .collect();
    }
    let mut out: Vec<String> = lines.iter().map(|line| named(line, &says)).collect();
    out.sort();
    Ok(out)
}

/// One of two children has a hidden result, and the person has alerts and changes that the guardians do not have. The
/// archives that the guardians get are the same, whole. They have the change that shows. They have no alert, not even
/// the one that the guardians have in their inbox: it names the genome file, and a minor's archive leaves out what names
/// that file (#600).
#[tokio::test]
async fn the_archives_of_two_children_are_the_same() -> R {
    let mut archives = Vec::new();
    for hidden in [true, false] {
        let e = env().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([dpyd("pgx", A)]);
        if hidden {
            doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
        }
        let mut c = e.db.pool.acquire().await?;
        let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &[], "g.json", None).await?;
        drop(c);
        for (n, step) in [
            Then::Release("B", "Benign"),
            Then::Release("B", "Pathogenic"),
            Then::Release("A", "Pathogenic"),
        ]
        .into_iter()
        .enumerate()
        {
            e.then(n, step, hidden).await?;
        }
        let of_person: i64 = sqlx::query_scalar("select count(*) from clinvar_alert where not minor")
            .fetch_one(&e.db.pool)
            .await?;
        assert!(of_person > 0, "the person has an alert");
        let files = e.zip("lucia").await?;
        assert!(
            files.keys().all(|name| !name.contains("clinvar_alert")),
            "a table of this rule"
        );
        let lines = whole(&files, true)?;
        let changes = lines
            .iter()
            .filter(|l| l.starts_with("ownhealth/genome_event.ndjson: "));
        assert_eq!(changes.count(), 1, "the change that shows");
        let alerts = lines.iter().filter(|line| line.contains("genome_reinterpretation"));
        assert_eq!(alerts.count(), 0, "an alert in the archive");
        // read last, because the archive has the log
        assert_eq!(e.inbox().await?.len(), 1, "the guardians' alert");
        archives.push([json!(whole(&files, false)?), json!(lines)]);
    }
    let [with, without] = &archives[..] else {
        anyhow::bail!("{}", archives.len())
    };
    let named = |lines: &Value| ("archive".to_string(), lines.clone());
    for (n, what) in ["the lines", "the rows that name each other"].iter().enumerate() {
        let differ = only_in_one(&named(&with[n]), &named(&without[n]));
        assert!(differ.is_empty(), "{what}\n{}", differ.join("\n"));
    }
    Ok(())
}

/// The archive of a person of age has their own alert, and not the one that the guardians had. Both name the genome file,
/// so an archive without the genome files has neither (#600).
#[tokio::test]
async fn the_archive_of_a_person_of_age_has_their_own_alert_with_its_file() -> R {
    let e = env().await?;
    let file = e.genome_file("LR-01", json!([dpyd("pgx", A)])).await?;
    e.weekly(1, "Pathogenic").await?;
    e.born("lucia", 30).await?;
    let alert = async |of_guardians: bool| -> anyhow::Result<Value> {
        let id: Uuid = sqlx::query_scalar(
            "select r.id from clinvar_alert a join review_item r on r.id = a.item_id \
             where a.minor = $1 and r.document_id = $2",
        )
        .bind(of_guardians)
        .bind(file)
        .fetch_one(&e.db.pool)
        .await?;
        Ok(json!(id))
    };
    let (own, of_guardians) = (alert(false).await?, alert(true).await?);
    assert_ne!(own, of_guardians, "one alert for each reader");
    // the switch for sensitive results opens the genome files too
    for with_files in [true, false] {
        e.switch("lucia", with_files).await?;
        let archive = e.archive("lucia").await?;
        let rows = |table: &str| -> Vec<Value> {
            let name = format!("ownhealth/{table}.ndjson");
            let rows = archive.iter().filter(|(file, _)| *file == name);
            rows.flat_map(|(_, rows)| rows.clone()).collect()
        };
        let has_file = rows("document").iter().any(|d| d["id"] == json!(file));
        assert_eq!(has_file, with_files, "the genome file, switch {with_files}");
        let mut alerts = rows("review_item");
        alerts.retain(|r| r["kind"] == "genome_reinterpretation");
        let alerts: Vec<Value> = alerts.iter().map(|r| json!([r["id"], r["document_id"]])).collect();
        let of_person: Vec<Value> = with_files.then(|| json!([own, file])).into_iter().collect();
        assert_eq!(alerts, of_person, "the person's own alert, switch {with_files}");
    }
    Ok(())
}

/// Counts the queries of a request, as sqlx logs them.
struct CountQueries(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountQueries {
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::WARN)
    }

    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Env {
    /// From now on every query of the app is logged, so [`CountQueries`] counts it.
    async fn log_queries(&mut self) -> R {
        let options = self.db.url.parse::<PgConnectOptions>()?.log_statements("warn".parse()?);
        self.rt.pool = PgPoolOptions::new().connect_with(options).await?;
        self.app = Router::new()
            .nest("/api", ownhealth_api::router())
            .with_state(self.rt.clone());
        Ok(())
    }

    /// `n` open alerts of Lucía, one second apart, for her guardians or for her. The ones with the higher `first` are
    /// older. A sensitive change is hidden from the guardians, and the words of her own alert withhold it.
    async fn store_alerts(&self, first: i64, n: i32, minor: bool, sensitive: bool) -> R {
        let alerts = "with e as (insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
             adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) select d.profile_id, d.id, $2 + n, \
             'significance_changed', 'TPMT', $5, false, false, '{}', '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', \
             '2026-10-12', true, (select f.fact_id from genome_finding f where f.dataset_id = d.id \
             and not (f.sensitive or f.adult_onset or f.carrier) order by f.fact_id limit 1) \
             from genome_dataset d, generate_series(1, $3) n where d.profile_id = $1 returning id, variation_id, dataset_id), \
             reader as (insert into genome_event_reader (event_id) select id from e), \
             item as (insert into review_item (household_id, profile_id, kind, ref_table, ref_id, document_id, reasons, payload, \
             created_at) select p.household_id, p.id, 'genome_reinterpretation', 'genome_event', e.id, d.document_id, '{clinvar_change}', \
             jsonb_build_object('event_id', e.id, 'withheld', $5 and not $4, 'unconfirmed', false, 'release_from', '2026-10-05', \
             'release_to', '2026-10-12'), now() - make_interval(secs => e.variation_id) \
             from e join genome_dataset d on d.id = e.dataset_id join profile p on p.id = d.profile_id returning id, ref_id) \
             insert into clinvar_alert (item_id, profile_id, variation_id, release_to, minor) \
             select item.id, $1, e.variation_id, '2026-10-12', $4 from item join e on e.id = item.ref_id";
        let made = sqlx::query(alerts)
            .bind(self.fam.profile("lucia"))
            .bind(first)
            .bind(n)
            .bind(minor)
            .bind(sensitive)
            .execute(&self.db.pool)
            .await?;
        assert_eq!(made.rows_affected(), u64::try_from(n)?);
        Ok(())
    }

    /// 50 items of Lucía's inbox after the first `offset`, and how many queries they cost.
    async fn page_of_alerts(&self, offset: usize) -> anyhow::Result<(usize, Value)> {
        let queries = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(CountQueries(queries.clone()));
        let uri = format!("/api/review?status=open&profile=lucia&limit=50&offset={offset}");
        let (status, page) = self.app("alex", None, &uri).with_subscriber(subscriber).await?;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["items"].as_array().map(Vec::len), Some(50), "a full page: {page}");
        Ok((queries.load(Ordering::Relaxed), page))
    }
}

/// The guardians open a full page of the inbox. A thousand older alerts of the person cost no query more, because the
/// query of the list leaves them out. Alerts of the guardians whose change is hidden now cost seven logged queries for
/// 200 of them, in the list and in the count: the next batch, two for whether she is a minor still, one question for the
/// whole batch, and three around that question, which open its savepoint with JIT off and end it.
#[tokio::test]
async fn a_page_costs_the_same_with_a_thousand_alerts_of_the_other_reader() -> R {
    let mut e = env().await?;
    e.child(false).await?;
    e.log_queries().await?;
    e.store_alerts(2_000_000, 60, true, false).await?;
    // the first request also asks for what the app keeps
    e.page_of_alerts(0).await?;
    let (queries, alone) = e.page_of_alerts(0).await?;
    assert!(queries > 0, "the statements are counted");
    e.store_alerts(3_000_000, 1000, false, false).await?;
    assert_eq!(
        e.page_of_alerts(0).await?,
        (queries, alone.clone()),
        "a thousand alerts of the person"
    );
    e.store_alerts(4_000_000, 1000, true, true).await?;
    let batches = 1000 / usize::try_from(SCAN_BATCH)?;
    assert_eq!(
        e.page_of_alerts(0).await?,
        (queries + 2 * 7 * batches, alone),
        "a thousand alerts of the guardians that do not show"
    );
    Ok(())
}

/// Alerts that show are decided a batch at a time too, in the counts and on the way to a later page. A thousand more of
/// them cost what their batches ask, and nothing for each alert (#602).
#[tokio::test]
async fn a_thousand_more_alerts_that_show_ask_nothing_each() -> R {
    for (years, sensitive) in [(8, false), (30, false), (30, true)] {
        let case = format!("{years} years old, sensitive {sensitive}");
        let mut e = env().await?;
        e.child(false).await?;
        e.born("lucia", years).await?;
        e.log_queries().await?;
        let minor = years < 18;
        e.store_alerts(3_000_000, 60, minor, sensitive).await?;
        // the first request also asks for what the app keeps
        e.page_of_alerts(0).await?;
        let (few, first) = e.page_of_alerts(0).await?;
        e.store_alerts(2_000_000, 1000, minor, sensitive).await?;
        let (many, page) = e.page_of_alerts(0).await?;
        assert_eq!(page["items"], first["items"], "the oldest alerts, {case}");
        let open = [&first, &page].map(|p| p["open_by_kind"]["genome_reinterpretation"].as_u64());
        assert_eq!(open, [Some(60), Some(1060)], "{case}");
        let batches = 1000 / usize::try_from(SCAN_BATCH)?;
        assert!(many <= few + 10 * batches, "{few} queries, then {many}, {case}");
        let (later, _) = e.page_of_alerts(1000).await?;
        assert!(
            later <= many + 10 * batches,
            "{many} queries, {later} for a later page, {case}"
        );
    }
    Ok(())
}

/// The inbox and its counts have the alerts that [`clinvar::alert_shown`] shows one by one, in the order they were made
/// on every page size: of a minor and of a person of age, with a change that is withheld, one that is not on file any
/// more, and an alert of an older app, which has no row of its own (#602).
#[tokio::test]
async fn the_inbox_has_the_alerts_that_show_one_by_one() -> R {
    // the guardians have neither the three that are kept back nor the one without its change
    for (years, shown) in [(8, 2), (30, 6)] {
        let e = env().await?;
        e.child(false).await?;
        e.born("lucia", years).await?;
        for (first, minor) in [(2_000_000, true), (3_000_000, false)] {
            e.store_alerts(first, 3, minor, false).await?;
            e.store_alerts(first + 100, 3, minor, true).await?;
            let gone = "update review_item set ref_id = gen_random_uuid() \
                 where id = (select item_id from clinvar_alert where variation_id = $1)";
            let gone = sqlx::query(gone).bind(first + 1).execute(&e.db.pool).await?;
            assert_eq!(gone.rows_affected(), 1);
        }
        let older = sqlx::query("delete from clinvar_alert where variation_id = 3000002")
            .execute(&e.db.pool)
            .await?;
        assert_eq!(older.rows_affected(), 1);

        let person = e.fam.profile("lucia");
        let mut c = e.db.pool.acquire().await?;
        let perm = effective_permission(&mut c, &e.guardian(), person).await?;
        let stored: Vec<ReviewItem> = sqlx::query_as(
            "select * from review_item where profile_id = $1 and kind = 'genome_reinterpretation' order by created_at, id",
        )
        .bind(person)
        .fetch_all(&mut *c)
        .await?;
        assert_eq!(stored.len(), 12);
        let mut one_by_one = Vec::new();
        for item in &stored {
            if let Some(payload) = clinvar::alert_shown(&mut c, item, &perm.profile).await? {
                one_by_one.push(json!([item.id, payload]));
            }
        }
        assert_eq!(one_by_one.len(), shown, "{years} years old");

        for limit in [1, 2, 100] {
            let mut inbox = Vec::new();
            loop {
                let uri = format!(
                    "/api/review?profile=lucia&kind=genome_reinterpretation&limit={limit}&offset={}",
                    inbox.len()
                );
                let (status, page) = e.app("alex", None, &uri).await?;
                assert_eq!(status, StatusCode::OK, "{page}");
                assert_eq!(page["open_by_kind"]["genome_reinterpretation"], json!(shown), "{page}");
                let items = page["items"].as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    break;
                }
                inbox.extend(items.iter().map(|i| json!([i["id"], i["payload"]])));
            }
            assert_eq!(inbox, one_by_one, "{years} years old, {limit} on a page");
        }
        let file = stored[0]
            .document_id
            .ok_or_else(|| anyhow::anyhow!("an alert without its file"))?;
        let of_file = shown_per_document(&mut c, &perm, &[file]).await?;
        assert_eq!(of_file.get(&file), Some(&i64::try_from(shown)?), "{years} years old");
    }
    Ok(())
}

/// The list of minors is read once for each scan of the queue, and the household can change its age of majority after that. An alert
/// whose reader changed is in no later batch (#602).
#[tokio::test]
async fn an_alert_whose_reader_changed_since_the_list_of_minors_is_left_out() -> R {
    for (age, later) in [(18, 16), (16, 18)] {
        let e = env().await?;
        e.child(false).await?;
        e.born("lucia", 17).await?;
        e.majority(age).await?;
        e.store_alerts(2_000_000, 3, age == 18, false).await?;
        let person = e.fam.profile("lucia");
        let mut c = e.db.pool.acquire().await?;
        let minors = clinvar::minors_among(&mut c, &[person]).await?;
        assert_eq!(minors.len(), usize::from(age == 18));
        let mut alerts: Vec<ReviewItem> =
            sqlx::query_as("select * from review_item where profile_id = $1 and kind = 'genome_reinterpretation'")
                .bind(person)
                .fetch_all(&mut *c)
                .await?;
        clinvar::leave_out_hidden_alerts(&mut c, &mut alerts, &minors).await?;
        assert_eq!(alerts.len(), 3, "of age at {age}");

        let changed = sqlx::query("update household_setting set value = $1 where key = 'age_of_majority'")
            .bind(json!(later))
            .execute(&mut *c)
            .await?;
        assert_eq!(changed.rows_affected(), 1);
        clinvar::leave_out_hidden_alerts(&mut c, &mut alerts, &minors).await?;
        assert_eq!(alerts.len(), 0, "of age at {age}, then at {later}");
    }
    Ok(())
}

/// Every question with the rules of the ClinVar changes runs without JIT, and a connection that comes back has it on
/// again: PostgreSQL compiled such a question for up to 5.4 s in the measured case (#707). `genome_event_reader`, which
/// every such question reads, is a view here. It counts whether JIT is on when a statement with the rules reads it, in a
/// sequence, which keeps the count when the transaction is rolled back.
#[tokio::test]
async fn the_rules_of_a_change_run_without_jit_and_leave_it_on() -> R {
    let e = env().await?;
    sqlx::raw_sql(
        "create sequence rules_with_jit; create sequence rules_without_jit; \
         create function count_rules() returns boolean language plpgsql stable as $$ begin \
           if current_query() like '%from genome_finding gn %' or current_query() like '%from genome_finding gs %' then \
             perform nextval((case current_setting('jit') when 'on' then 'rules_with_jit' else 'rules_without_jit' end)::regclass); \
           end if; \
           return true; \
         end $$; \
         alter table genome_event_reader rename to genome_event_reader_row; \
         create view genome_event_reader as select * from genome_event_reader_row where count_rules();",
    )
    .execute(&e.db.pool)
    .await?;
    let asked = async || -> anyhow::Result<(bool, bool)> {
        let counts: (bool, bool) =
            sqlx::query_as("select a.is_called, b.is_called from rules_with_jit a, rules_without_jit b")
                .fetch_one(&e.db.pool)
                .await?;
        sqlx::raw_sql("alter sequence rules_with_jit restart; alter sequence rules_without_jit restart")
            .execute(&e.db.pool)
            .await?;
        // whoever gets one of these connections next has JIT again
        let mut open = Vec::new();
        for _ in 0..e.db.pool.size() {
            let mut c = e.db.pool.acquire().await?;
            let jit: String = sqlx::query_scalar("show jit").fetch_one(&mut *c).await?;
            assert_eq!(jit, "on", "the next user of a connection");
            open.push(c);
        }
        Ok(counts)
    };

    // a change that the guardians read, so every reader below has an answer to give
    e.files_with_a_change(&[("SHOWS", Some(dpyd("pgx", A)))], false).await?;
    assert_eq!(asked().await?, (false, true), "the comparison");
    let page = events(&e.rt, &e.guardian(), "lucia")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(page["events"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(asked().await?, (false, true), "the list of the app");
    let page = e
        .tool("list_genome_comparisons", json!({"profile": "lucia", "view": "events"}))
        .await?;
    assert_eq!(page["data"]["items"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(asked().await?, (false, true), "the list of an agent");
    assert_eq!(e.alerts("lucia").await?, [CHANGED]);
    assert_eq!(asked().await?, (false, true), "the inbox");
    let archive = e.archive("lucia").await?;
    let changes = archive.iter().find(|(file, _)| file == "ownhealth/genome_event.ndjson");
    assert_eq!(
        changes.map(|(_, rows)| rows.len()),
        Some(1),
        "the change in the archive"
    );
    assert_eq!(asked().await?, (false, true), "the archive");
    Ok(())
}

/// The setting `jit` for the next statement.
async fn jit(conn: &mut sqlx::PgConnection) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("show jit").fetch_one(conn).await?)
}

/// The caller goes on in its own transaction. It has JIT as it was before the question: after the answer, and after a
/// question that was only dropped. That holds too for a caller who had switched it off.
#[tokio::test]
async fn a_caller_has_jit_as_before_in_the_same_transaction() -> R {
    let e = env().await?;
    let mut tx = e.db.pool.begin().await?;
    for own in ["on", "off"] {
        if own == "off" {
            sqlx::query("set local jit = off").execute(&mut *tx).await?;
        }
        assert_eq!(jit(&mut tx).await?, own, "before the question");
        let mut ask = withdrawal::without_jit(&mut tx).await?;
        assert_eq!(jit(&mut ask).await?, "off", "in the question");
        withdrawal::jit_as_before(ask).await?;
        assert_eq!(jit(&mut tx).await?, own, "after the answer");
        let mut ask = withdrawal::without_jit(&mut tx).await?;
        assert_eq!(jit(&mut ask).await?, "off", "in a question that is dropped");
        drop(ask);
        assert_eq!(jit(&mut tx).await?, own, "after a question that was dropped");
    }
    Ok(())
}

impl Env {
    /// One more genome file of the person with the same results: its dataset.
    async fn one_more_file(&self, slug: &str, mut doc: Value) -> anyhow::Result<Uuid> {
        doc["subject"]["sample_id"] = json!("ANOTHER");
        let mut c = self.db.pool.acquire().await?;
        let (house, person) = (self.fam.household_id, self.fam.profile(slug));
        let (file, _) =
            synthetic::seed_genome(&mut c, &self.rt.blobs, house, person, &doc, &[], "another.json", None).await?;
        Ok(
            sqlx::query_scalar("select id from genome_dataset where document_id = $1")
                .bind(file)
                .fetch_one(&mut *c)
                .await?,
        )
    }

    /// The withdrawals of the archive (the finding, the reason, whether it was restored), and the findings that the
    /// app lists as withdrawn to the same reader.
    async fn withdrawals(&self, slug: &str) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
        let (status, page) = self
            .app("alex", None, &format!("/api/profiles/{slug}/genome/withdrawn"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{page}");
        let listed = page["items"].as_array().into_iter().flatten();
        let name = "ownhealth/genome_finding_withdrawal.ndjson";
        let files = self.archive(slug).await?;
        let rows = files.iter().filter(|(n, _)| n == name).flat_map(|(_, rows)| rows);
        Ok((
            rows.map(|r| json!([r["fact_id"], r["reason"], !r["restored_at"].is_null()]))
                .collect(),
            listed.map(|f| f["fact_id"].clone()).collect(),
        ))
    }

    /// The finding of `gene` in the synthetic file, and the datasets that hold it, the oldest first.
    async fn copies(&self, slug: &str, gene: &str) -> anyhow::Result<(String, Vec<Uuid>)> {
        let rows: Vec<(String, Uuid)> = sqlx::query_as(
            "select f.fact_id, f.dataset_id from genome_finding f join genome_dataset d on d.id = f.dataset_id \
             where f.profile_id = $1 and f.gene = $2 order by d.imported_at",
        )
        .bind(self.fam.profile(slug))
        .bind(gene)
        .fetch_all(&self.db.pool)
        .await?;
        let fact = rows.first().map(|r| r.0.clone()).unwrap_or_default();
        assert!(!fact.is_empty() && rows.iter().all(|r| r.0 == fact), "{rows:?}");
        Ok((fact, rows.into_iter().map(|r| r.1).collect()))
    }

    async fn flag(&self, column: &str, fact: &str, dataset: Uuid) -> R {
        let sql = format!("update genome_finding set {column} = true where fact_id = $1 and dataset_id = $2");
        let mut tx = self.db.pool.begin().await?;
        // the row guard lets no writer change `adult_onset`: this stands for a file that came with the flag
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fact)
            .bind(dataset)
            .execute(&mut *tx)
            .await?;
        assert_eq!(done.rows_affected(), 1);
        tx.commit().await?;
        Ok(())
    }
}

/// Issue 598: a finding that shows is in a second file too, and that copy is kept back. The archive holds its
/// withdrawal as it does without the second file, before and after the finding is restored.
#[tokio::test]
async fn a_withdrawal_is_in_the_archive_whatever_copy_another_file_keeps_back() -> R {
    // the copy that is kept back (none: one file; 0 is the older) and by which flag: a restore lowers `carrier` when
    // the rule for it does not hold, and never lowers `adult_onset`
    for (hidden, flag) in [
        (None, "adult_onset"),
        (Some(0), "adult_onset"),
        (Some(1), "adult_onset"),
        (Some(0), "carrier"),
        (Some(1), "carrier"),
    ] {
        let e = env().await?;
        e.child(false).await?;
        if hidden.is_some() {
            let mut doc = synthetic::lucia_facts();
            if let Some(facts) = doc["facts"].as_array_mut() {
                facts.retain(|f| f["gene"] == "TPMT");
            }
            e.one_more_file("lucia", doc).await?;
        }
        let (fact, copies) = e.copies("lucia", "TPMT").await?;
        assert_eq!(copies.len(), if hidden.is_some() { 2 } else { 1 });
        if let Some(i) = hidden {
            e.flag(flag, &fact, copies[i]).await?;
        }
        let lucia = e.fam.profile("lucia");
        let mut c = e.db.pool.acquire().await?;
        withdrawal::withdraw(&mut c, lucia, &fact, "a made-up reason", None).await?;
        let (archive, listed) = e.withdrawals("lucia").await?;
        assert_eq!(listed, [json!(fact)], "the app, copy kept back: {hidden:?} by {flag}");
        assert_eq!(
            archive,
            [json!([fact, "a made-up reason", false])],
            "the archive, copy kept back: {hidden:?} by {flag}"
        );

        let open: Uuid = sqlx::query_scalar("select id from genome_finding_withdrawal where fact_id = $1")
            .bind(&fact)
            .fetch_one(&mut *c)
            .await?;
        withdrawal::restore(&mut c, lucia, &fact, open, None).await?;
        let kept_back: i64 = sqlx::query_scalar(
            "select count(*) from genome_finding where fact_id = $1 and (sensitive or adult_onset or carrier)",
        )
        .bind(&fact)
        .fetch_one(&mut *c)
        .await?;
        assert_eq!(
            kept_back == 1,
            hidden.is_some() && flag == "adult_onset",
            "after the restore, copy kept back: {hidden:?} by {flag}"
        );
        let (archive, listed) = e.withdrawals("lucia").await?;
        assert!(listed.is_empty(), "restored: {listed:?}");
        assert_eq!(
            archive,
            [json!([fact, "a made-up reason", true])],
            "restored, copy kept back: {hidden:?} by {flag}"
        );

        // kept back in every file: the withdrawal stays out
        for dataset in &copies {
            e.flag("adult_onset", &fact, *dataset).await?;
        }
        withdrawal::withdraw(&mut c, lucia, &fact, "a made-up reason", None).await?;
        let (archive, listed) = e.withdrawals("lucia").await?;
        assert!(listed.is_empty() && archive.is_empty(), "{listed:?} {archive:?}");
    }
    Ok(())
}

/// An adult whose switch for sensitive results is off: the newer copy of a finding speaks for it in the app, so it
/// decides about the archive too.
#[tokio::test]
async fn the_archive_of_an_adult_holds_the_withdrawals_that_the_app_lists() -> R {
    // how many files hold the finding, the copy that is sensitive (0 is the older), and whether the app lists it
    for (files, sensitive, shows) in [
        (1, None, true),
        (1, Some(0), false),
        (2, None, true),
        (2, Some(0), true),
        (2, Some(1), false),
    ] {
        let case = format!("{files} files, sensitive copy {sensitive:?}");
        let e = env().await?;
        let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
        let doc = synthetic::alex_facts();
        let mut c = e.db.pool.acquire().await?;
        synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &doc, &[], "first.json", None).await?;
        if files == 2 {
            e.one_more_file("alex", doc).await?;
        }
        e.switch("alex", false).await?;
        let (fact, copies) = e.copies("alex", "CYP2C19").await?;
        assert_eq!(copies.len(), files, "{case}");
        if let Some(i) = sensitive {
            e.flag("sensitive", &fact, copies[i]).await?;
        }
        withdrawal::withdraw(&mut c, alex, &fact, "a made-up reason", None).await?;
        let (archive, listed) = e.withdrawals("alex").await?;
        let archived: Vec<Value> = archive.iter().map(|r| r[0].clone()).collect();
        let expected = if shows { vec![json!(fact)] } else { vec![] };
        assert_eq!(listed, expected, "the app: {case}");
        assert_eq!(archived, expected, "the archive: {case}");
    }
    Ok(())
}

impl Env {
    /// The digests in the person's log of uploads. The app and the archive say the same.
    async fn uploads(&self, slug: &str) -> anyhow::Result<Vec<Value>> {
        let of = |rows: &[Value]| -> Vec<Value> {
            let rows = rows.iter().filter(|r| r["resource_type"] == "upload");
            rows.map(|r| r["resource_ids"].clone()).collect()
        };
        let (status, log) = self.app("alex", None, &format!("/api/audit?profile={slug}")).await?;
        assert_eq!(status, StatusCode::OK, "{log}");
        let app = of(log["items"].as_array().map_or(&[][..], Vec::as_slice));
        let archive = self.archive(slug).await?;
        let stored = archive.iter().find(|(file, _)| file == "ownhealth/audit_event.ndjson");
        assert_eq!(
            of(stored.map_or(&[][..], |(_, rows)| rows)),
            app,
            "the archive of {slug}"
        );
        Ok(app)
    }

    /// The log entry that an upload of these files for the person writes.
    async fn upload(&self, slug: &str, digests: &[String]) -> R {
        let mut entry = AuditEvent::new("user", "ui", "import");
        entry.actor_id = Some(self.fam.user("alex"));
        entry.profile_id = Some(self.fam.profile(slug));
        entry.resource_type = Some("upload".into());
        entry.resource_ids = Some(digests.to_vec());
        let mut c = self.db.pool.acquire().await?;
        write_audit(&mut c, &entry).await?;
        Ok(())
    }

    /// An upload of an assistant for alex: accepted when it became a document, at once or through a job. Its item.
    async fn sent(&self, bytes: i64, document: Option<Uuid>, through_job: Option<Uuid>) -> anyhow::Result<Uuid> {
        let (house, alex) = (self.fam.household_id, self.fam.profile("alex"));
        let mut c = self.db.pool.acquire().await?;
        let token: Uuid = sqlx::query_scalar("select id from api_token limit 1")
            .fetch_one(&mut *c)
            .await?;
        let transfer = Uuid::new_v4();
        let change = McpChange {
            draft: ChangeDraft {
                record_kind: import_transfer::REVIEW_RECORD_KIND.into(),
                op: ChangeOp::Add,
                target: None,
                reason: None,
                fields: Some(Map::from_iter([
                    ("kind".into(), json!("document")),
                    ("format".into(), json!("pdf")),
                    ("bytes".into(), json!(bytes)),
                ])),
                based_on: Vec::new(),
            },
            category: "read:records".into(),
            sensitive: false,
            manage: false,
            checks: Vec::new(),
            previous_fields: Map::new(),
            next_fields: None,
            required_documents: Vec::new(),
            replaces_note: None,
            unassessed_checks: None,
        };
        let item = ReviewItemIn {
            kind: MCP_CHANGE_KIND.into(),
            household_id: Some(house),
            profile_id: Some(alex),
            proposed_by_token: Some(token),
            ref_table: Some(import_transfer::REF_TABLE.into()),
            ref_id: Some(transfer),
            payload: serde_json::to_value(change)?,
            ..ReviewItemIn::default()
        };
        let item = create_item(&mut c, &item).await?;
        let job: Option<i64> = match through_job {
            Some(document) => Some(
                sqlx::query_scalar(
                    "insert into job (kind, payload, state, result) values ('test.import', '{}', 'done', $1) \
                     returning id",
                )
                .bind(json!({"document_id": document}))
                .fetch_one(&mut *c)
                .await?,
            ),
            None => None,
        };
        sqlx::query(
            "insert into import_transfer (id, token_id, household_id, profile_id, kind, metadata, expected_bytes, \
             expires_at, proposal_id, document_id, job_id) \
             values ($1, $2, $3, $4, 'document', '', $5, now() + interval '1 day', $6, $7, $8)",
        )
        .bind(transfer)
        .bind(token)
        .bind(house)
        .bind(alex)
        .bind(bytes)
        .bind(item)
        .bind(document)
        .bind(job)
        .execute(&mut *c)
        .await?;
        if document.or(through_job).is_some() {
            sqlx::query("update review_item set status = 'accepted', decided_at = now() where id = $1")
                .bind(item)
                .execute(&mut *c)
                .await?;
        }
        Ok(item)
    }

    /// A failed genome import of alex with this error: its job and its review item.
    async fn failed_job(&self, error: &str) -> R {
        let alex = self.fam.profile("alex");
        let job: i64 = sqlx::query_scalar(
            "insert into job (kind, payload, state, last_error) values ('import.genome_facts', \
             jsonb_build_object('profile_id', $1::text, 'filename', 'a.json'), 'dead', $2) returning id",
        )
        .bind(alex.to_string())
        .bind(error)
        .fetch_one(&self.db.pool)
        .await?;
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload) values ($1, $2, 'job_failed', $3)",
        )
        .bind(self.fam.household_id)
        .bind(alex)
        .bind(json!({"job_id": job, "kind": "import.genome_facts", "attempts": 1, "error": error}))
        .execute(&self.db.pool)
        .await?;
        Ok(())
    }
}

/// The log hides the files of a genome import from the moment they are sent, also when the import fails, by the rule
/// of the file route. A file that is not stored here, as when the import waits or was refused, shows no digest to anyone
/// (#633).
#[tokio::test]
async fn the_log_hides_the_files_of_a_genome_import_at_every_stage() -> R {
    let e = env().await?;
    let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
    let doc = synthetic::alex_facts();
    // the bytes of the facts file, before any import
    let mut tx = e.db.pool.begin().await?;
    let (file, _) = synthetic::seed_genome(&mut tx, &e.rt.blobs, house, alex, &doc, &[], "facts.json", None).await?;
    let facts: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(file)
        .fetch_one(&mut *tx)
        .await?;
    tx.rollback().await?;
    // the calls file is an open document of alex too: the import closes it
    let calls = e.rt.blobs.put_bytes(BlobOwner::Profile(alex), b"made-up calls")?;
    let mut c = e.db.pool.acquire().await?;
    let report = NewDocument {
        filename: Some("report.txt"),
        doc_type: Some("lab_report"),
        ..NewDocument::upload(house, Some(alex), &calls, "text/plain", 13)
    };
    create_document(&mut c, &report).await?;
    // lucia has a report with the same bytes
    let hers =
        e.rt.blobs
            .put_bytes(BlobOwner::Profile(e.fam.profile("lucia")), b"made-up calls")?;
    assert_eq!(hers, calls);
    let report = NewDocument {
        filename: Some("report.txt"),
        doc_type: Some("lab_report"),
        ..NewDocument::upload(house, Some(e.fam.profile("lucia")), &hers, "text/plain", 13)
    };
    create_document(&mut c, &report).await?;
    let uploaded = [facts, calls, "5e".repeat(32)];
    let [facts, calls, _] = uploaded.each_ref().map(String::as_str);
    e.upload("alex", &uploaded).await?;
    e.upload("lucia", &uploaded).await?;
    assert_eq!(e.uploads("alex").await?, [json!(["", calls, ""])], "no import yet");

    let job: i64 = sqlx::query_scalar(
        "insert into job (kind, payload) values ('import.genome_facts', jsonb_build_object('profile_id', $1::text, \
         'blob_sha256', $2::text, 'files', jsonb_build_object('a.vcf.gz', $3::text))) returning id",
    )
    .bind(alex.to_string())
    .bind(facts)
    .bind(calls)
    .fetch_one(&mut *c)
    .await?;
    let all = all_scopes();
    let without = |scope: &str| {
        let mut scopes = all.clone();
        scopes.remove(scope);
        scopes
    };
    for state in ["queued", "dead", "done"] {
        sqlx::query("update job set state = $2 where id = $1")
            .bind(job)
            .bind(state)
            .execute(&mut *c)
            .await?;
        if state == "done" {
            synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &doc, &[], "facts.json", None).await?;
        }
        // the facts file is a document of alex only once its import is done
        let stored = if state == "done" { facts } else { "" };
        for (scopes, on, expected) in [
            (all.clone(), true, [stored, calls, ""]),
            (all.clone(), false, ["", "", ""]),
            // may open a genome file, but not every other file
            (without("read:wearables"), true, [stored, calls, ""]),
            // may open neither
            (without("read:sensitive"), true, ["", "", ""]),
        ] {
            set_grant(&mut c, e.fam.user("alex"), alex, "owner", Some(&scopes), None, None).await?;
            sqlx::query("update profile set genome_sensitive_ui = $2 where id = $1")
                .bind(alex)
                .bind(on)
                .execute(&mut *c)
                .await?;
            let what = format!("import {state}, switch {on}, {} scopes", scopes.len());
            assert_eq!(e.uploads("alex").await?, [json!(expected)], "{what}");
        }
        // the import of one person says nothing of the same bytes sent for another
        assert_eq!(e.uploads("lucia").await?, [json!(["", calls, ""])], "import {state}");
    }
    Ok(())
}

/// Without the cycle history a reader still sees the digest of every document they may open, in the log and in the
/// archive. The original of the cycle import stays hidden.
#[tokio::test]
async fn the_log_shows_an_open_file_to_a_reader_without_the_cycle_history() -> R {
    let e = env().await?;
    let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
    let mut c = e.db.pool.acquire().await?;
    let mut uploaded = Vec::new();
    for (name, doc_type) in [("report.txt", "lab_report"), ("days.csv", CYCLE_DOC_TYPE)] {
        let sha = e.rt.blobs.put_bytes(BlobOwner::Profile(alex), name.as_bytes())?;
        let document = NewDocument {
            filename: Some(name),
            doc_type: Some(doc_type),
            ..NewDocument::upload(house, Some(alex), &sha, "text/plain", 10)
        };
        create_document(&mut c, &document).await?;
        uploaded.push(sha);
    }
    uploaded.push("5e".repeat(32)); // a file that became no document
    e.upload("alex", &uploaded).await?;
    assert_eq!(
        e.uploads("alex").await?,
        [json!([uploaded[0], uploaded[1], ""])],
        "every scope"
    );

    let only_report = [json!([uploaded[0], "", ""])];
    let mut scopes = all_scopes();
    scopes.remove("read:sensitive");
    set_grant(&mut c, e.fam.user("alex"), alex, "owner", Some(&scopes), None, None).await?;
    assert_eq!(
        e.uploads("alex").await?,
        only_report,
        "a grant without the cycle history"
    );

    // No grant opens everything but the cycle history, since the key of the history is the one of sensitive records.
    // The exporter takes any reach, so it must not depend on that.
    let reach = ExportReach {
        cycle: false,
        cycle_cgm: false,
        ..ExportReach::FULL
    };
    let mut zip = std::io::Cursor::new(Vec::new());
    export_profile_for(&mut c, &e.rt.blobs, alex, &mut zip, "zip", reach).await?;
    let mut logged = Vec::new();
    for (name, body) in ownhealth_auth::testing::unzip(&zip.into_inner())? {
        if name == "ownhealth/audit_event.ndjson" {
            for line in String::from_utf8(body)?.lines() {
                let row: Value = serde_json::from_str(line)?;
                if row["resource_type"] == "upload" {
                    logged.push(row["resource_ids"].clone());
                }
            }
        }
    }
    assert_eq!(logged, only_report, "an archive of everything but the cycle history");
    Ok(())
}

/// Issue 599: a reader who may not open a genome file gets neither its size nor a digest of it, in any place that
/// tells of the file. One who may open it gets them all. The switch for sensitive results decides here.
#[tokio::test]
async fn a_file_the_reader_may_not_open_shows_no_size_and_no_digest() -> R {
    const INPUT_BYTES: i64 = 7_654_321;
    const SENT_BYTES: i64 = 8_765_432;
    const WAITING_BYTES: i64 = 6_543_217;
    let e = env().await?;
    let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
    let mut doc = synthetic::alex_facts();
    doc["inputs"] = json!([{"kind": "cram", "path": "/made/up/sample.cram", "bytes": INPUT_BYTES}]);
    let mut c = e.db.pool.acquire().await?;
    let (file, _) = synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &doc, &[], "facts.json", None).await?;
    let (digest, size): (String, i64) =
        sqlx::query_as("select encode(blob_sha256, 'hex'), size_bytes from document where id = $1")
            .bind(file)
            .fetch_one(&mut *c)
            .await?;
    let src: String =
        sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and gene = 'CYP2C19'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    // a source that names its import by the digest, as an import without an id of its own does
    let key = format!("doc-{}", &digest[..12]);
    let cited = format!("{key}/Observation/1");
    sqlx::query("update src set import_ref = $2, fhir_bundle_key = $3 where id = $1")
        .bind(&src)
        .bind(&cited)
        .bind(&key)
        .execute(&mut *c)
        .await?;
    drop(c);
    // the second file became no document
    let uploaded = [digest.clone(), "5e".repeat(32)];
    e.upload("alex", &uploaded).await?;
    // two uploads of an assistant that became this file, one of them through a job, and one that waits
    let sent = [
        (e.sent(SENT_BYTES, Some(file), None).await?, SENT_BYTES),
        (e.sent(SENT_BYTES, None, Some(file)).await?, SENT_BYTES),
        (e.sent(WAITING_BYTES, None, None).await?, WAITING_BYTES),
    ];
    // a resource of this file that an import held
    let held: Uuid = sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, document_id, payload) \
         values ($1, $2, 'fhir_unmapped', $3, $4) returning id",
    )
    .bind(house)
    .bind(alex)
    .bind(file)
    .bind(json!({
        "projection": null, "note": "not-done", "resource_type": "Immunization", "json_pointer": "/entry/0/resource",
        "src": {"import_ref": cited, "fhir_bundle_key": key},
        "observation": {"report_key": format!("{key}/DiagnosticReport/1")},
        "resource": {"resourceType": "Immunization", "status": "not-done", "vaccineCode": {"text": "Influenza"}},
    }))
    .fetch_one(&e.db.pool)
    .await?;
    // the error of a failed import as an older version stored it
    e.failed_job(&format!(
        "ValueError: a.vcf.gz: its sha256 ({}…) matches no file",
        &digest[..12]
    ))
    .await?;

    for opens in [true, false] {
        sqlx::query("update profile set genome_sensitive_ui = $2, genome_sensitive_agents = $2 where id = $1")
            .bind(alex)
            .bind(opens)
            .execute(&e.db.pool)
            .await?;
        let (status, details) = e.app("alex", None, &format!("/api/documents/{file}")).await?;
        assert_eq!(status, StatusCode::OK, "{details}");
        let (_, list) = e.app("alex", None, "/api/profiles/alex/documents").await?;
        let (_, files) = e.app("alex", None, "/api/profiles/alex/genome/files").await?;
        let (_, log) = e.app("alex", None, "/api/audit?profile=alex").await?;
        let source = e.tool("get_source", json!({"src_id": src})).await?;
        let (status, route) = e.app("alex", None, &format!("/api/sources/{src}")).await?;
        assert_eq!(status, StatusCode::OK, "{route}");
        let archive = e.archive("alex").await?;
        let rows = |name: &str| {
            let name = format!("ownhealth/{name}.ndjson");
            let of_table = archive.iter().filter(|(n, _)| *n == name);
            of_table.flat_map(|(_, rows)| rows.clone()).collect::<Vec<_>>()
        };
        let uploads = |entries: &[Value]| {
            let upload = entries.iter().filter(|r| r["resource_type"] == "upload");
            upload.map(|r| r["resource_ids"].clone()).collect::<Vec<_>>()
        };
        let shown = |v: Value| if opens { v } else { Value::Null };
        let logged = if opens { json!([digest, ""]) } else { json!(["", ""]) };

        assert_eq!(details["id"], json!(file));
        assert_eq!(details["size_bytes"], shown(json!(size)), "details, opens {opens}");
        assert_eq!(
            source["data"]["document"]["sha256"],
            shown(json!(digest)),
            "source: {source}"
        );
        assert_eq!(route["document"]["id"], json!(file));
        assert_eq!(route["document"]["sha256"], shown(json!(digest)), "route: {route}");
        assert_eq!(route["import_ref"], shown(json!(cited)), "route: {route}");
        let kept = rows("review_item");
        let mut proposals = Vec::new();
        for (id, bytes) in sent {
            // the size leaves an accepted upload for everyone, whatever became of it
            let (status, expected) = if bytes == WAITING_BYTES {
                ("open", json!(bytes))
            } else {
                ("accepted", Value::Null)
            };
            let (_, list) = e
                .app("alex", None, &format!("/api/review?profile=alex&status={status}"))
                .await?;
            let (_, one) = e.app("alex", None, &format!("/api/review/{id}")).await?;
            let listed = list["items"].as_array().cloned().unwrap_or_default();
            let one_only = std::slice::from_ref(&one);
            for (place, items) in [("list", &listed[..]), ("item", one_only), ("archive", &kept[..])] {
                let item = items.iter().find(|i| i["id"] == json!(id));
                let item = item.ok_or_else(|| anyhow::anyhow!("{place}: no item, opens {opens}"))?;
                let fields = &item["payload"]["draft"]["fields"];
                assert_eq!(fields["format"], "pdf", "{place}: {item}");
                assert_eq!(fields["bytes"], expected, "{place}, opens {opens}: {item}");
            }
            proposals.extend([list, one]);
        }
        let uri = "/api/review?profile=alex&status=open&kind=fhir_unmapped";
        let (_, held_list) = e.app("alex", None, uri).await?;
        let (_, held_one) = e.app("alex", None, &format!("/api/review/{held}")).await?;
        let in_archive = kept.iter().find(|i| i["id"] == json!(held));
        assert_eq!(in_archive.is_some(), opens, "the held resource in the archive");
        let cards = [("list", &held_list["items"][0]), ("item", &held_one)];
        for (place, item) in cards.into_iter().chain(in_archive.map(|item| ("archive", item))) {
            assert_eq!(item["id"], json!(held), "{place}, opens {opens}: {item}");
            assert_eq!(item["document_id"], json!(file), "{place}: {item}");
            for name in ["/src/import_ref", "/src/fhir_bundle_key", "/observation/report_key"] {
                let name = item["payload"].pointer(name).unwrap_or(&Value::Null);
                assert_eq!(*name, Value::Null, "{place}, opens {opens}: {item}");
            }
        }
        proposals.extend([held_list, held_one]);
        // the digits of a digest leave a stored error for everyone
        for error in e.import_errors("alex").await? {
            assert_eq!(error, "ValueError: a.vcf.gz: its sha256 (…) matches no file");
        }
        let stored = rows("src");
        let stored = stored.iter().find(|r| r["id"] == json!(src));
        let refs = ["import_ref", "fhir_bundle_key"].map(|k| stored.map(|r| r[k].clone()));
        assert_eq!(
            refs,
            [&cited, &key].map(|v| Some(shown(json!(v)))),
            "src of the archive, opens {opens}"
        );
        let provenance = archive.iter().filter(|(n, _)| n == "fhir/Provenance.ndjson");
        let provenance = format!("{:?}", provenance.collect::<Vec<_>>());
        assert!(provenance.contains(&src), "{provenance}");
        assert_eq!(provenance.contains(&cited), opens, "provenance, opens {opens}");
        let input = &files["datasets"][0]["inputs"][0];
        assert_eq!(input["path"], "/made/up/sample.cram", "{files}");
        assert_eq!(input["bytes"], shown(json!(INPUT_BYTES)), "files, opens {opens}");
        let entries = log["items"].as_array().cloned().unwrap_or_default();
        assert_eq!(uploads(&entries), std::slice::from_ref(&logged), "log, opens {opens}");
        assert_eq!(
            uploads(&rows("audit_event")),
            [logged],
            "log of the archive, opens {opens}"
        );
        let datasets = rows("genome_dataset");
        assert_eq!(datasets.len(), 1);
        let digests = ["facts_sha256", "facts_blob", "vcf_blob"].map(|k| datasets[0].get(k).is_some());
        assert_eq!(digests, [opens; 3], "dataset, opens {opens}: {}", datasets[0]);
        assert_eq!(datasets[0]["inputs"][0]["path"], "/made/up/sample.cram");
        assert_eq!(datasets[0]["inputs"][0]["bytes"], shown(json!(INPUT_BYTES)));

        // and nowhere else in these answers
        if !opens {
            for (name, answer) in [
                ("details", details.to_string()),
                ("list", list.to_string()),
                ("files", files.to_string()),
                ("log", log.to_string()),
                ("source", source.to_string()),
                ("route", route.to_string()),
                ("review", json!(proposals).to_string()),
                ("archive", format!("{archive:?}")),
            ] {
                assert!(!answer.contains(&digest[..12]), "a digest in: {name}");
                assert!(!answer.contains(&INPUT_BYTES.to_string()), "a size in: {name}");
                assert!(!answer.contains(&SENT_BYTES.to_string()), "an upload's size in: {name}");
            }
        }
    }
    // the answers leave digests out, the stored log does not: its chain still verifies
    let mut c = e.db.pool.acquire().await?;
    let stored: Vec<Vec<String>> =
        sqlx::query_scalar("select resource_ids from audit_event where resource_type = 'upload'")
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(stored, [uploaded]);
    let chain = ownhealth_core::audit::verify_chain(&mut c).await?;
    assert!(chain.ok() && chain.verified > 0, "{chain:?}");
    Ok(())
}

/// The rows of one table in an archive.
fn rows_of(archive: &[(String, Vec<Value>)], file: &str) -> Vec<Value> {
    let of_table = archive.iter().filter(|(name, _)| name == file);
    of_table.flat_map(|(_, rows)| rows.clone()).collect()
}

/// Issue 633: a file moved to another person. The log and the sources of the person it left name it by no digest any
/// more, to a reader with every right. Nothing tells that the other person has the file. The digest is back once the
/// file is sent again.
#[tokio::test]
async fn a_file_that_moved_away_shows_no_digest() -> R {
    let e = env().await?;
    let (house, alex, lucia) = (e.fam.household_id, e.fam.profile("alex"), e.fam.profile("lucia"));
    let mut c = e.db.pool.acquire().await?;
    let mut sent = Vec::new();
    for (name, bytes) in [
        ("moved.txt", &b"made-up report"[..]),
        ("kept.txt", &b"another report"[..]),
    ] {
        let sha = e.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
        let document = NewDocument {
            filename: Some(name),
            doc_type: Some("lab_report"),
            ..NewDocument::upload(house, Some(alex), &sha, "text/plain", 14)
        };
        let id = create_document(&mut c, &document).await?.id;
        sent.push((id, sha));
    }
    let [(moved, digest), (kept, other)] = &sent[..] else {
        anyhow::bail!("two files");
    };
    // the third file never was one of alex
    let uploaded = [digest.clone(), other.clone(), "5e".repeat(32)];
    e.upload("alex", &uploaded).await?;

    // sources of alex: of the file that moves, of no file but named by it, of a page of the other file that a manifest
    // cites (`archive::manifest_citation`), of the other file, and an ordinary name that has hex digits
    let key = DigestKey::File.of(digest);
    let mut sources = Vec::new();
    for (document, reference) in [
        (Some(*moved), format!("{key}/Observation/1")),
        (None, format!("{key}/Observation/2")),
        (None, format!("archive:{digest}#L4")),
        (Some(*kept), format!("archive:{digest}#L5")),
        (Some(*kept), format!("{}/Observation/1", DigestKey::File.of(other))),
        (None, "bundle-0123456789abcdef/Observation/1".to_string()),
    ] {
        let src = SrcIn {
            profile_id: Some(alex),
            document_id: document,
            import_ref: Some(reference.clone()),
            ..SrcIn::new("fhir_import")
        };
        sources.push((create_src(&mut c, &src).await?, reference));
    }

    let mut away = Vec::new();
    for stage in ["here", "moved", "deleted", "sent again"] {
        match stage {
            "moved" => {
                sqlx::query("update document set profile_id = $1 where id = $2")
                    .bind(lucia)
                    .bind(moved)
                    .execute(&mut *c)
                    .await?;
            }
            // nobody has the file: alex gets the same answers as when lucia has it
            "deleted" => {
                sqlx::query("update document set profile_id = null where id = $1")
                    .bind(moved)
                    .execute(&mut *c)
                    .await?;
            }
            "sent again" => {
                let document = NewDocument {
                    filename: Some("again.txt"),
                    doc_type: Some("lab_report"),
                    ..NewDocument::upload(house, Some(alex), digest, "text/plain", 14)
                };
                create_document(&mut c, &document).await?;
            }
            _ => {}
        }
        let has = matches!(stage, "here" | "sent again");
        let first = if has { digest.as_str() } else { "" };
        assert_eq!(e.uploads("alex").await?, [json!([first, other, ""])], "{stage}");

        let archive = e.archive("alex").await?;
        let stored = rows_of(&archive, "ownhealth/src.ndjson");
        let provenance = json!(rows_of(&archive, "fhir/Provenance.ndjson")).to_string();
        let mut answers = Vec::new();
        for (i, (src, reference)) in sources.iter().enumerate() {
            // the source of the file that moved stays with that file, also when the same bytes come again
            let shows = match i {
                0 => stage == "here",
                1..=3 => has,
                _ => true,
            };
            let expected = if shows { json!(reference) } else { Value::Null };
            let (status, route) = e.app("alex", None, &format!("/api/sources/{src}")).await?;
            // the source of a file that is not on this profile is closed as a whole
            let answer = if i == 0 && !shows {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            assert_eq!(status, answer, "{stage}, {reference}: {route}");
            if status == StatusCode::OK {
                assert_eq!(route["import_ref"], expected, "{stage}, {reference}: {route}");
            }
            let row = stored.iter().find(|r| r["id"] == json!(src));
            assert_eq!(
                row.map(|r| r["import_ref"].clone()),
                Some(expected.clone()),
                "{stage}, {reference}: archive"
            );
            assert_eq!(
                provenance.contains(reference),
                shows,
                "{stage}, {reference}: provenance"
            );
            answers.push((status, route["import_ref"].clone(), expected));
        }
        if !has {
            let all = format!("{:?}", e.uploads("alex").await?);
            assert!(!all.contains(&digest[..12]), "{stage}: {all}");
            assert!(!format!("{archive:?}").contains(&digest[..12]), "{stage}: archive");
            away.push(answers);
        }
    }
    assert_eq!(away[0], away[1], "lucia's copy tells nothing");
    Ok(())
}

/// Issue 633: a citation names the manifest of an archive by its whole digest. An open file whose digest only starts
/// with the same 12 digits is another file.
#[tokio::test]
async fn a_manifest_is_known_by_its_whole_digest() -> R {
    let e = env().await?;
    let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
    let mut c = e.db.pool.acquire().await?;
    let gone = "ab".repeat(32);
    let near = format!("{}{}", &gone[..12], "5e".repeat(26));
    let document = NewDocument {
        filename: Some("near.txt"),
        doc_type: Some("lab_report"),
        ..NewDocument::upload(house, Some(alex), &near, "text/plain", 14)
    };
    let file = create_document(&mut c, &document).await?.id;
    let mut sources = Vec::new();
    for (digest, shows) in [(&gone, false), (&near, true)] {
        for document in [None, Some(file)] {
            let reference = format!("archive:{digest}#L4");
            let src = SrcIn {
                profile_id: Some(alex),
                document_id: document,
                import_ref: Some(reference.clone()),
                ..SrcIn::new("fhir_import")
            };
            let expected = if shows { json!(reference) } else { Value::Null };
            sources.push((create_src(&mut c, &src).await?, document, expected));
        }
    }
    let stored = rows_of(&e.archive("alex").await?, "ownhealth/src.ndjson");
    for (src, document, expected) in sources {
        let (status, route) = e.app("alex", None, &format!("/api/sources/{src}")).await?;
        assert_eq!(status, StatusCode::OK, "{route}");
        assert_eq!(route["import_ref"], expected, "the panel, beside {document:?}: {route}");
        let row = stored.iter().find(|r| r["id"] == json!(src));
        let kept = row.map(|r| r["import_ref"].clone());
        assert_eq!(kept, Some(expected), "the archive, beside {document:?}");
    }
    Ok(())
}

/// Issue 633: a device archive is deleted once its readings are filed. Its digest shows only to who manages the
/// profile and may open the readings, while the person still has them. The result of the import job tells it to
/// nobody.
#[tokio::test]
async fn the_digest_of_a_device_archive_shows_to_who_manages_the_profile() -> R {
    for (flag, job) in [
        ("garmin", "import.garmin_zip"),
        ("strava", "import.strava_zip"),
        ("fitbit_takeout", "import.fitbit_takeout"),
    ] {
        let e = env().await?;
        let (house, alex, lucia) = (e.fam.household_id, e.fam.profile("alex"), e.fam.profile("lucia"));
        let user = e.fam.user("alex");
        let mut c = e.db.pool.acquire().await?;
        let archive = "a5".repeat(32);
        let readings = e.rt.blobs.put_bytes(BlobOwner::Profile(lucia), flag.as_bytes())?;
        let document = NewDocument {
            filename: Some("readings.jsonl"),
            doc_type: Some("wearables"),
            ..NewDocument::upload(house, Some(lucia), &readings, "application/x-ndjson", 6)
        };
        let id = create_document(&mut c, &document).await?.id;
        let details = json!({flag: {"archive_sha256": archive, "files": 3}});
        sqlx::query("update document set flags = $2 where id = $1")
            .bind(id)
            .bind(&details)
            .execute(&mut *c)
            .await?;
        let job: i64 = sqlx::query_scalar(
            "insert into job (kind, payload, state, result) values ($1, jsonb_build_object('profile_id', $2::text), \
             'done', $3) returning id",
        )
        .bind(job)
        .bind(lucia.to_string())
        .bind(&details)
        .fetch_one(&mut *c)
        .await?;
        e.upload("lucia", std::slice::from_ref(&archive)).await?;

        let all = all_scopes();
        let mut no_wearables = all.clone();
        no_wearables.remove("read:wearables");
        // the details of an archive go only to who may open every file of the household (#682), the log asks for less
        for (household, role, scopes, sees_file, shows) in [
            (false, "guardian", &all, true, true),
            (true, "guardian", &all, true, true),
            // may open the readings, and does not manage the profile
            (true, "caregiver", &all, true, false),
            (true, "guardian", &no_wearables, false, false),
        ] {
            set_grant(&mut c, user, lucia, role, Some(scopes), None, None).await?;
            if household {
                for (slug, role) in [("sam", "viewer"), ("carmen", "caregiver")] {
                    set_grant(&mut c, user, e.fam.profile(slug), role, Some(&all), None, None).await?;
                }
            }
            let what = format!("{flag}, {role}, {} scopes, every file {household}", scopes.len());
            let digest = if shows { archive.as_str() } else { "" };
            if role == "guardian" {
                // the app and the archive, which only a manager makes
                assert_eq!(e.uploads("lucia").await?, [json!([digest])], "{what}");
            } else {
                let (status, log) = e.app("alex", None, "/api/audit?profile=lucia").await?;
                assert_eq!(status, StatusCode::OK, "{what}: {log}");
                let entries = log["items"].as_array().cloned().unwrap_or_default();
                let logged: Vec<_> = entries.iter().filter(|r| r["resource_type"] == "upload").collect();
                assert_eq!(logged.len(), 1, "{what}: {log}");
                assert_eq!(logged[0]["resource_ids"], json!([digest]), "{what}");
            }

            let (status, one) = e.app("alex", None, &format!("/api/documents/{id}")).await?;
            let (_, list) = e.app("alex", None, "/api/profiles/lucia/documents").await?;
            let listed = list["items"].as_array().cloned().unwrap_or_default();
            let listed = listed.into_iter().find(|d| d["id"] == json!(id));
            assert_eq!(
                (status == StatusCode::OK, listed.is_some()),
                (sees_file, sees_file),
                "{what}"
            );
            let mut expected = details[flag].clone();
            if !shows && let Some(expected) = expected.as_object_mut() {
                expected.shift_remove("archive_sha256");
            }
            if !household {
                expected = json!({});
            }
            for (place, document) in [("details", sees_file.then_some(one)), ("list", listed)] {
                if let Some(document) = document {
                    assert_eq!(document["flags"][flag], expected, "{what}, {place}: {document}");
                }
            }

            let (status, jobs) = e.app("alex", None, &format!("/api/jobs?ids={job}")).await?;
            assert_eq!(status, StatusCode::OK, "{what}: {jobs}");
            let result = match (sees_file, household) {
                (false, _) => Value::Null,
                (true, true) => json!({flag: {"files": 3}}),
                (true, false) => json!({"reasons": {}, flag: {}}),
            };
            assert_eq!(jobs["jobs"][0]["result"], result, "{what}: {jobs}");
        }

        // the readings go to alex, and the digest with them
        set_grant(&mut c, user, lucia, "guardian", Some(&all), None, None).await?;
        sqlx::query("update document set profile_id = $1 where id = $2")
            .bind(alex)
            .bind(id)
            .execute(&mut *c)
            .await?;
        e.upload("alex", std::slice::from_ref(&archive)).await?;
        assert_eq!(e.uploads("lucia").await?, [json!([""])], "{flag}, moved");
        assert_eq!(e.uploads("alex").await?, [json!([archive])], "{flag}, moved");
        // the stored flag keeps it: the order of repeated archives reads it
        let stored: Value = sqlx::query_scalar("select flags from document where id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(stored, details);
    }
    Ok(())
}

/// The name of an import can come from the digest of a part of its file, as that of a health card does. The source of a
/// file that a reader may not open shows no such name, in the app and in the archive (#599).
#[tokio::test]
async fn a_source_of_a_closed_file_shows_no_name_made_of_a_digest() -> R {
    let e = env().await?;
    let (house, alex) = (e.fam.household_id, e.fam.profile("alex"));
    let mut c = e.db.pool.acquire().await?;
    let facts = synthetic::alex_facts();
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, alex, &facts, &[], "facts.json", None).await?;
    let src: String =
        sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and gene = 'CYP2C19'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    drop(c);
    let part = "0123456789abcdef".repeat(4);
    for opens in [true, false] {
        sqlx::query("update profile set genome_sensitive_ui = $2, genome_sensitive_agents = $2 where id = $1")
            .bind(alex)
            .bind(opens)
            .execute(&e.db.pool)
            .await?;
        for key in DigestKey::ALL {
            let name = key.of(&part);
            let cited = format!("{name}/Observation/1");
            sqlx::query("update src set import_ref = $2, fhir_bundle_key = $3 where id = $1")
                .bind(&src)
                .bind(&cited)
                .bind(&name)
                .execute(&e.db.pool)
                .await?;
            let (status, route) = e.app("alex", None, &format!("/api/sources/{src}")).await?;
            assert_eq!(status, StatusCode::OK, "{route}");
            let shown = if opens { json!(cited) } else { Value::Null };
            assert_eq!(route["import_ref"], shown, "opens {opens}: {route}");
            let archive = format!("{:?}", e.archive("alex").await?);
            assert!(archive.contains(&src));
            assert_eq!(archive.contains(&cited), opens, "archive, opens {opens}: {name}");
            assert_eq!(
                archive.contains("0123456789ab"),
                opens,
                "archive, opens {opens}: {name}"
            );
        }
    }
    Ok(())
}

/// With the session report on, the log keeps how long the arguments of each call of an agent were. For the parts of a
/// file they add up to its size, so no view shows them (#599).
#[tokio::test]
async fn the_parts_of_an_upload_add_up_to_no_size() -> R {
    let e = env().await?;
    sqlx::query("insert into household_setting (household_id, key, value) values ($1, 'mcp_session_report', 'true')")
        .bind(e.fam.household_id)
        .execute(&e.db.pool)
        .await?;
    let mut file = b"%PDF-1.7 synthetic staged upload".to_vec();
    file.resize(3000, b' ');
    let digest: String = Sha256::digest(&file).iter().map(|b| format!("{b:02x}")).collect();
    let begun = e
        .tool(
            "begin_import",
            json!({
                "profile": "alex", "purpose": "document", "format": "pdf", "filename": "synthetic.pdf",
                "bytes": file.len(), "sha256": digest, "request_id": Uuid::new_v4(),
            }),
        )
        .await?;
    let mut offset = 0;
    for part in file.chunks(1000) {
        let sent = json!({
            "profile": "alex", "transfer_id": begun["data"]["transfer_id"], "request_id": Uuid::new_v4(),
            "offset": offset, "bytes_base64": STANDARD.encode(part),
        });
        e.tool("append_import_chunk", sent).await?;
        offset += part.len();
    }
    // the stored entries hold a length each, so the views below leave something out
    let stored: Vec<Option<i32>> =
        sqlx::query_scalar("select arg_bytes from audit_event where tool = 'append_import_chunk' order by id")
            .fetch_all(&e.db.pool)
            .await?;
    assert_eq!(stored.len(), 3);
    assert!(stored.iter().all(|n| n.is_some_and(|n| n > 1000)), "{stored:?}");

    let (status, log) = e.app("alex", None, "/api/audit?profile=alex&limit=500").await?;
    assert_eq!(status, StatusCode::OK, "{log}");
    let (status, report) = e.app("alex", None, "/api/mcp/session-report").await?;
    assert_eq!(status, StatusCode::OK, "{report}");
    let archive = e.archive("alex").await?;
    let in_zip = archive
        .iter()
        .filter(|(name, _)| name == "ownhealth/audit_event.ndjson");
    let sessions = report["sessions"].as_array().cloned().unwrap_or_default();
    let totals = sessions
        .iter()
        .flat_map(|s| s["tools"].as_array().cloned().unwrap_or_default());
    for (view, rows, entries) in [
        ("log", log["items"].as_array().cloned().unwrap_or_default(), 3),
        ("archive", in_zip.flat_map(|(_, rows)| rows.clone()).collect(), 3),
        ("report", totals.collect::<Vec<_>>(), 1),
    ] {
        let parts: Vec<_> = rows.iter().filter(|r| r["tool"] == "append_import_chunk").collect();
        assert_eq!(parts.len(), entries, "{view}");
        for part in parts {
            assert!(part["arg_bytes"].is_null(), "{view}: {part}");
            let said = part["args_summary"].as_str().unwrap_or_default();
            assert!(!said.contains("offset") && !said.contains("bytes"), "{view}: {part}");
        }
        // the other tools keep theirs, where the view has it
        if view != "log" {
            let begun = rows.iter().find(|r| r["tool"] == "begin_import");
            assert!(
                begun.is_some_and(|r| r["arg_bytes"].as_i64() > Some(0)),
                "{view}: {begun:?}"
            );
        }
    }
    Ok(())
}
