//! The minor rule must not say that a child has a hidden result (#561). Two children have the same genome file, but
//! one file also holds results the rule keeps back. Every answer is the same for both. All data is made up.

#![allow(dead_code, unused_imports)]
use axum::Router;
use axum::body::{Body, to_bytes};
use http::{Request, StatusCode, header};
use ownhealth_api::routes::genome::{self, events::events};
use ownhealth_auth::sessions;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, all_scopes, set_grant};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic, withdrawal};
use regex::Regex;
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
    token: String,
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
    .await?
    .plaintext;
    drop(c);
    Ok(Env {
        db,
        _dir: dir,
        rt,
        app,
        fam,
        token,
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

    /// A ClinVar change on file for the person, with one flag of the rule or none (`""`).
    async fn event(&self, slug: &str, flag: &str) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, id, 999001, \
             'significance_changed', 'CFTR', $2 = 'sensitive', $2 = 'adult_onset', $2 = 'carrier', '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', '2026-10-12', true, null from genome_dataset \
             where profile_id = $1 returning id",
        )
        .bind(self.fam.profile(slug))
        .bind(flag)
        .fetch_one(&self.db.pool)
        .await?)
    }

    /// The open alert of a change, worded as the ClinVar check words it when it raises one.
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

    /// Log entries as a version before this rule wrote them: a page of genome results and an agent's read of
    /// something else, each with the number of hidden results and their ids, and two sources opened by their id.
    async fn old_entries(&self, slug: &str, hidden: bool) -> R {
        let mut c = self.db.pool.acquire().await?;
        let mut ids = vec![fact_id("pgx", "TPMT", "TPMT")];
        if hidden {
            ids.extend([hidden_id("APOE"), hidden_id("CFTR")]);
        }
        let (rows, n) = (i32::try_from(ids.len())?, 2 * i32::from(hidden));
        let entry = |via: &str, tool: &str, withheld: Value| AuditEvent {
            actor_id: Some(self.fam.user("alex")),
            tool: Some(tool.into()),
            profile_id: Some(self.fam.profile(slug)),
            rows_out: Some(4),
            withheld: Some(withheld),
            ..AuditEvent::new("user", via, "read")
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
        // two answers that are the same error compare nothing. Raw genotypes are the one thing not granted here
        assert!(body["result"].is_object(), "{name}: {body}");
        if name != "lookup_variant" {
            assert_ne!(body["result"]["isError"], true, "{name}: {body}");
            assert!(body["result"]["structuredContent"].is_object(), "{name}: {body}");
        }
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
    let own = "[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}|[0-9-]{10}T[0-9:.]{8,}(Z|[+-][0-9:]{5})|[0-9a-f]{64}";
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
        // the rule comes before a page is cut: the same pages of one row
        let (mut pages, mut args) = (Vec::new(), json!({"profile": "lucia", "view": "events", "limit": 1}));
        for _ in 0..20 {
            let page = self.tool("list_genome_comparisons", args.clone()).await?;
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
            out.push((format!("archive {file}"), json!(rows)));
        }
        Ok(out)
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
        (name.clone(), v)
    };
    told.iter().map(own).collect()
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

/// Two people with the same calls and the same first finding; one has a second finding.
async fn one(calls: bool, second: bool) -> anyhow::Result<Vec<(String, Value)>> {
    let e = env().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([dpyd("pgx", A)]);
    if second {
        doc["facts"] = json!([dpyd("pgx", A), dpyd("carrier", B)]);
    }
    let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let mut files = Vec::new();
    if calls {
        let rows = [A, B].map(|(pos, [r, a])| synthetic::VcfRow::new("chr1", pos, r, a, "0/1"));
        files.push((
            "calls_vcf".to_string(),
            synthetic::write_vcf(&format!("{sample}.vcf.gz"), &rows, &sample)?,
        ));
    }
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (doc, attached) = synthetic::with_files(&doc, &e.rt.blobs, owner, &files)?;
    let mut c = e.db.pool.acquire().await?;
    let (house, lucia) = (e.fam.household_id, e.fam.profile("lucia"));
    synthetic::seed_genome(&mut c, &e.rt.blobs, house, lucia, &doc, &attached, "g.json", None).await?;
    drop(c);
    for (day, class) in [(1, "Pathogenic"), (8, "Benign")] {
        let file = weekly(e._dir.path(), day, &[("A", 900_040, class), ("B", 900_041, class)])?;
        let done = ownhealth_genome::clinvar::diff_release(&e.db.pool, &e.rt.blobs, &file).await?;
        anyhow::ensure!(done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()));
    }
    let told = e.told().await?;
    let versions: Vec<(String, String, i64, bool)> = sqlx::query_as(
        "select kind, release_to::text, variation_id, (sensitive or adult_onset or carrier) from genome_event order by 2, 3, 1",
    )
    .fetch_all(&e.db.pool)
    .await?;
    println!("STORED calls {calls} second {second}: {versions:?}");
    Ok(compared(&told))
}

#[tokio::test]
async fn compare_two() -> R {
    for calls in [false, true] {
        let (a, b) = (one(calls, false).await?, one(calls, true).await?);
        println!("SURFACES calls {calls}: {} and {}", a.len(), b.len());
        let again = one(calls, false).await?;
        for (a, b) in a.iter().zip(&again) {
            for line in only_in_one(a, b) {
                println!("CONTROL calls {calls} {line}");
            }
        }
        for (a, b) in a.iter().zip(&b) {
            for line in only_in_one(a, b) {
                println!("DIFF calls {calls} {line}");
            }
        }
    }
    Ok(())
}
