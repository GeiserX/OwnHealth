//! The minor rule must not say that a child has a hidden result (#561). Two children have the same genome file, but
//! one file also holds results the rule keeps back. Every answer is the same for both. All data is made up.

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
        let body = self
            .agent("tools/call", name, json!({"name": name, "arguments": args}))
            .await?;
        // two answers that are the same error compare nothing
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
    for flag in ["carrier", "adult_onset", "sensitive"] {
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
    let e = env().await?;
    e.child(false).await?;
    e.born("lucia", 17).await?;
    e.alert(e.event("lucia", "carrier").await?, true).await?;
    assert_eq!(e.alerts("lucia").await?, Vec::<String>::new());
    e.majority(16).await?;
    assert_eq!(e.alerts("lucia").await?, [CHANGED]);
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
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, id, 999001, \
             'significance_changed', 'HFE', $2 = 'sensitive', $2 = 'adult_onset', false, '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-10-05', '2026-10-12', true, $3 from genome_dataset \
             where profile_id = $1 returning id",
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
            sqlx::query_scalar("select (payload ->> 'withheld')::boolean from review_item where ref_id = $1")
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
