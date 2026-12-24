//! How long the page and the agent tool take on a large made-up genome file.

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
}

fn hidden_id(gene: &str) -> String {
    let facts = synthetic::lucia_facts();
    let own = |f: &&Value| f["gene"] == gene;
    let fact = facts["facts"].as_array().into_iter().flatten().find(own);
    fact.and_then(|f| f["id"].as_str()).unwrap_or_default().to_string()
}

const DATA: &str = r#"
truncate genome_dataset cascade;
truncate genome_finding_withdrawal;
-- {facts} results of 3 variants each, {lines} lines, {second} 1 = with one hidden result per 10 lines, {other} rows of other data sets
set session_replication_role = replica;
insert into genome_dataset (id, profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, owngenome_version, db_versions, src_id)
 select ('00000000-0000-0000-0000-00000000000'||n)::uuid, '{person}', 'S', 'wgs', 'x', decode(md5(n::text),'hex'), '\x00', 'x', '{}', 'src_speed'||n from generate_series(1,4) n;
-- result i: three variants, at i*1000 + 0, 10 and 20; no VariationID, as an allele-only result
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001', '{person}', 'f_'||lpad(to_hex(i),16,'0'), 'pgx', 'G'||(i % 60), 'E1', 'high', false, false, false, 'src_made1_'||i,
  jsonb_build_object('gene','G'||(i%60),'summary',repeat('A made-up result. ',20),'variants',(select jsonb_agg(jsonb_build_object('chrom','chr'||(1+i%22),'pos',i*1000+v*10,'ref','G','alt','A','vrs_id',md5(i||'-'||v),
  'genotype',jsonb_build_object('call_state','alt','gt','0/1','zygosity','het'))) from generate_series(0,2) v)) from generate_series(1,{facts}) i;
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001', '{person}', 'f_'||lpad(to_hex(900000+i),16,'0'), 'carrier', 'G'||(i % 60), 'E1', 'high', true, false, false, 'src_made2_'||i,
  jsonb_build_object('gene','G'||(i%60),'variants',jsonb_build_array(jsonb_build_object('chrom','chr'||(1+i%22),'pos',i*1000+500,'ref','G','alt','A',
  'genotype',jsonb_build_object('call_state','alt','gt','0/1','zygosity','het')))) from generate_series(10,{lines},10) i where {second} = 1;
-- a line without a place and without a result, one record per result in turn
insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier, old, new, release_from, release_to, alerted, created_at)
 select '{person}','00000000-0000-0000-0000-000000000001', n, 'upgraded_to_plp','G'||((1+(n-1)%{facts})%60), false,false,false,'{}','{"class":"plp","stars":2,"significance":"Pathogenic"}','2026-09-28','2026-10-01',true, now()-interval '9 days' from generate_series(1,{lines}) n;
-- the stored rows: at the result's own first variant, or, one in ten, at a variant only the hidden result has
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select '00000000-0000-0000-0000-000000000001','2026-10-01', n, 'G', 'Pathogenic', 2, (1+(1+(n-1)%{facts})%22)::text, (1+(n-1)%{facts})*1000, 'G','A' from generate_series(1,{lines}) n where n%10<>0 and 1 = 1;
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select '00000000-0000-0000-0000-000000000001','2026-10-01', n, 'G', 'Pathogenic', 2, (1+n%22)::text, n*1000+500, 'G','A' from generate_series(10,{lines},10) n where {second} = 1;
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select ('00000000-0000-0000-0000-00000000000'||(2+n%3))::uuid,'2026-10-01', n, 'G', 'Benign', 1, (1+n%22)::text, n*1000, 'G','A' from generate_series(1,{other}) n;
insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at) select '{person}','f_'||lpad(to_hex(1),16,'0'),'x',now()-interval '1 day';
analyze;

"#;

const SHAPES: &str = r#"
set session_replication_role = replica;
truncate genome_event, genome_finding, genome_dataset, clinvar_carried, clinvar_withdrawn_baseline, genome_finding_withdrawal cascade;
insert into genome_dataset (id, profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, owngenome_version, db_versions, src_id)
 select ('00000000-0000-0000-0000-00000000000'||n)::uuid, '{person}', 'S', 'wgs', 'x', decode(md5(n::text),'hex'), '\x00', 'x', '{}', 'src_speed'||n from generate_series(1,4) n;
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001', '{person}', 'f_'||lpad(to_hex(i),16,'0'), 'pgx', 'G'||(i % 100000), 'E1', 'high', false, false, false, 'src_made3_'||i,
  jsonb_build_object('gene','G'||(i%100000),'summary',repeat('A made-up result. ',20),'variants',(select jsonb_agg(jsonb_build_object('chrom','chr'||(1+i%22),'pos',i*1000+v*10,'ref','G','alt','A','vrs_id',md5(i||'-'||v),
  'genotype',jsonb_build_object('call_state','alt','gt','0/1','zygosity','het'))) from generate_series(0,2) v)) from generate_series(1,{facts}) i;
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001', '{person}', 'f_'||lpad(to_hex(900000+i),16,'0'), 'carrier', 'G'||(i % 100000), 'E1', 'high', true, false, false, 'src_made4_'||i,
  jsonb_build_object('gene','G'||(i%100000),'variants',jsonb_build_array(jsonb_build_object('chrom','chr'||(1+i%22),'pos',i*1000+500,'ref','G','alt','A',
  'genotype',jsonb_build_object('call_state','alt','gt','0/1','zygosity','het')))) from generate_series(10,{lines},10) i where {second} = 1;
insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier, old, new, release_from, release_to, alerted, created_at)
 select '{person}','00000000-0000-0000-0000-000000000001', n, 'upgraded_to_plp','G'||((1+(n-1)%{facts})%100000), false,false,false,'{}','{"class":"plp","stars":2,"significance":"Pathogenic"}','2026-09-28','2026-10-01',true, now()-interval '9 days' from generate_series(1,{lines}) n;
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select '00000000-0000-0000-0000-000000000001','2026-10-01', n, 'G', 'Pathogenic', 2, (1+(1+(n-1)%{facts})%22)::text, (1+(n-1)%{facts})*1000, 'G','A' from generate_series(1,{lines}) n where n%10<>0 and 1 = 1;
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select '00000000-0000-0000-0000-000000000001','2026-10-01', n, 'G', 'Pathogenic', 2, (1+n%22)::text, n*1000+500, 'G','A' from generate_series(10,{lines},10) n where {second} = 1;
insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele)
 select ('00000000-0000-0000-0000-00000000000'||(2+n%3))::uuid,'2026-10-01', n, 'G', 'Benign', 1, (1+n%22)::text, n*1000, 'G','A' from generate_series(1,{other}) n;
insert into genome_event (profile_id,dataset_id,variation_id,kind,gene,sensitive,adult_onset,carrier,old,new,release_to,alerted)
 select '{person}','00000000-0000-0000-0000-000000000001', n, 'significance_changed','G'||(n%100000), false,false,true,'{}','{}','2026-10-01',false from generate_series(10,{lines},10) n where {second}=1;
insert into genome_event (profile_id,dataset_id,variation_id,kind,gene,sensitive,adult_onset,carrier,old,new,release_to,alerted,chrom,pos,ref_allele,alt_allele,fact_id)
 select '{person}','00000000-0000-0000-0000-000000000001', 2000000+n, 'stars_changed','G'||((1+(n-1)%{facts})%100000), false,false,false,'{}','{}','2026-10-01',false,
 case when n%2=0 then (1+(1+(n-1)%{facts})%22)::text end, case when n%2=0 then (1+(n-1)%{facts})*1000 end, case when n%2=0 then 'G' end, case when n%2=0 then 'A' end,
 case when n%2=1 then 'f_'||lpad(to_hex(1+(n-1)%{facts}),16,'0') end from generate_series(1,100) n;
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001','{person}','f_'||lpad(to_hex(800000+i),16,'0'), 'risk_marker','G'||(i%100000),'E1','high', i%3=0, i%3=1, i%3=2,'src_made5_'||i,
 jsonb_build_object('gene','G'||(i%100000),'variants',jsonb_build_array(jsonb_build_object('chrom',case when 1+i%22=1 then 'NC_000001.11' else 'chr'||(1+i%22) end,'pos',i*1000+case i%4 when 3 then 700 else 0 end,
 'ref',case i%4 when 1 then 'GTT' else 'G' end,'alt',case i%4 when 0 then 'C' when 1 then 'ATT' when 2 then 'A' else 'T' end,'genotype',jsonb_build_object('call_state',case when i%7=0 then 'ref' else 'alt' end)))) from generate_series(1,40) i where {second}=1;
insert into genome_event (profile_id,dataset_id,variation_id,kind,gene,sensitive,adult_onset,carrier,old,new,release_to,alerted)
 select '{person}','00000000-0000-0000-0000-000000000001', 3000000+i*10+k, 'vus_resolved','G'||(i%100000), false,false,false,'{}','{}','2026-10-01',false from generate_series(1,40) i, generate_series(0,2) k;
insert into clinvar_carried (dataset_id,release_date,variation_id,gene,significance,stars,chrom,pos,ref_allele,alt_allele)
 select '00000000-0000-0000-0000-000000000001','2026-10-01',3000000+i*10+k,'G','Pathogenic',2,(1+i%22)::text, i*1000+case when k=1 then 700 else 0 end,'G',case k when 0 then 'C' when 1 then 'T' else 'A' end from generate_series(1,40) i, generate_series(0,1) k where {second}=1 and i%7<>0 and i%4 = case k when 0 then 0 else 3 end;
insert into clinvar_withdrawn_baseline (dataset_id,variation_id,significance,stars,release_date,chrom,pos,ref_allele,alt_allele)
 select '00000000-0000-0000-0000-000000000001',3000000+i*10+2,'Pathogenic',2,'2026-10-01',(1+i%22)::text,i*1000+case when i%2=0 then 0 else 700 end,'G',case when i%2=0 then 'A' else 'T' end from generate_series(1,40) i where i%2=0 or ({second}=1 and i%4=3 and i%7<>0);
analyze;
"#;

#[tokio::test]
async fn which_lines_the_lists_have() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    sqlx::query(
        "insert into src (id, profile_id, kind, actor_kind) values ('src_speed1', $1, 'genome_facts', 'system')",
    )
    .bind(lucia)
    .execute(&e.db.pool)
    .await?;
    e.switch("lucia", true).await?;
    for second in [1, 0] {
        let mut data = SHAPES.to_string();
        for (k, v) in [
            ("{person}", lucia.to_string()),
            ("{facts}", "1000".to_string()),
            ("{lines}", "1000".to_string()),
            ("{second}", second.to_string()),
            ("{other}", "1200000".to_string()),
        ] {
            data = data.replace(k, &v);
        }
        let mut c = e.db.pool.acquire().await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(data)).execute(&mut *c).await?;
        for away in ["0", "1", "5", "20", "20+"] {
            let rest = if away == "20+" {
                "carrier or sensitive or adult_onset"
            } else {
                "false"
            };
            let n = away.trim_end_matches('+');
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "set session_replication_role = replica; truncate genome_finding_withdrawal; \
                 insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at) \
                 select '{lucia}', 'f_' || lpad(to_hex(n), 16, '0'), 'x', now() - interval '1 day' from generate_series(1, {n}) n \
                 union all select profile_id, fact_id, 'x', now() - interval '1 day' from genome_finding where {rest}; \
                 analyze genome_finding_withdrawal; set session_replication_role = origin"
            )))
            .execute(&mut *c)
            .await?;
            for (reader, age) in [("minor", 8), ("adult", 30)] {
                e.born("lucia", age).await?;
                let got = events(&e.rt, &e.guardian(), "lucia")
                    .await
                    .map_err(|x| anyhow::anyhow!("{x:?}"))?;
                let page = names(&got["events"]);
                println!(
                    "IDS {reader} {second} {away} page {} {}",
                    got["withheld"],
                    page.join(",")
                );
                let (mut agent, mut cursor, mut kept) = (Vec::new(), Value::Null, Value::Null);
                loop {
                    let mut args = json!({"profile": "lucia", "view": "events", "limit": 100});
                    if cursor.is_string() {
                        args["cursor"] = cursor.clone();
                    }
                    let got = e.tool("list_genome_comparisons", args).await?;
                    agent.extend(names(&got["data"]["items"]));
                    if kept.is_null() {
                        kept = got["withheld"].clone();
                    }
                    cursor = got["next_cursor"].clone();
                    if !cursor.is_string() {
                        println!("KEYS {:?}", got.as_object().map(|o| o.keys().collect::<Vec<_>>()));
                        break;
                    }
                }
                agent.sort();
                println!("IDS {reader} {second} {away} agent {kept} {}", agent.join(","));
                anyhow::ensure!(
                    page.len() > 500 && agent.len() > 500,
                    "too few: {} {}",
                    page.len(),
                    agent.len()
                );
            }
        }
    }
    Ok(())
}

fn names(list: &Value) -> Vec<String> {
    let mut all: Vec<String> = list
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| {
            format!(
                "{}/{}",
                x["variation_id"],
                x["kind"].as_str().unwrap_or("?").chars().next().unwrap_or('?')
            )
        })
        .collect();
    all.sort();
    all
}

fn page_sql() -> String {
    format!(
        "select e.id from genome_event e join genome_dataset d on d.id = e.dataset_id and d.profile_id = e.profile_id \
         where e.profile_id = $1 and d.status in ('current', 'superseded') and not {}",
        withdrawal::withdrawn_event_sql("e", "null", true)
    )
}

#[tokio::test]
async fn how_long_the_lists_take() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    sqlx::query(
        "insert into src (id, profile_id, kind, actor_kind) values ('src_speed1', $1, 'genome_facts', 'system')",
    )
    .bind(lucia)
    .execute(&e.db.pool)
    .await?;
    println!("SQL {} bytes", withdrawal::withdrawn_event_sql("e", "null", true).len());
    let mut slowest = (0.0, String::new());
    for (facts, lines) in [(5, 5), (214, 200), (1000, 1000)] {
        for second in [0, 1] {
            let mut c = e.db.pool.acquire().await?;
            let mut data = DATA.to_string();
            for (k, v) in [
                ("{person}", lucia.to_string()),
                ("{facts}", facts.to_string()),
                ("{lines}", lines.to_string()),
                ("{second}", second.to_string()),
                ("{other}", if facts == 5 { "0" } else { "1200000" }.to_string()),
            ] {
                data = data.replace(k, &v);
            }
            let fresh = data.replace("analyze;", "");
            sqlx::raw_sql("alter table genome_event set (autovacuum_enabled = false); alter table genome_finding set (autovacuum_enabled = false); \
                 alter table clinvar_carried set (autovacuum_enabled = false); alter table genome_dataset set (autovacuum_enabled = false)")
                .execute(&mut *c)
                .await?;
            sqlx::raw_sql(sqlx::AssertSqlSafe(fresh)).execute(&mut *c).await?;
            sqlx::raw_sql("delete from pg_statistic where starelid in ('genome_event'::regclass, 'genome_finding'::regclass, 'clinvar_carried'::regclass, 'genome_dataset'::regclass, 'genome_finding_withdrawal'::regclass)").execute(&mut *c).await?;
            sqlx::query("set session_replication_role = origin")
                .execute(&mut *c)
                .await?;
            for (away, stats) in [(1, false), (1, true), (5, true), (20, true)] {
                if facts == 5 && away > 1 {
                    continue;
                }
                if stats {
                    sqlx::raw_sql("analyze").execute(&mut *c).await?;
                }
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "set session_replication_role = replica; truncate genome_finding_withdrawal; \
                     insert into genome_finding_withdrawal (profile_id, fact_id, reason, withdrawn_at) \
                     select '{lucia}', 'f_' || lpad(to_hex(n), 16, '0'), 'x', now() - interval '1 day' from generate_series(1, {away}) n; \
                     set session_replication_role = origin"
                ))).execute(&mut *c).await?;
                let what =
                    format!("{facts} results, {lines} lines, second {second}, withdrawn {away}, statistics {stats}");
                let (mut page, mut agent, mut shown) = (Vec::new(), Vec::new(), (0, 0));
                for _ in 0..if facts == 1000 { 2 } else { 5 } {
                    let t = std::time::Instant::now();
                    let got = events(&e.rt, &e.guardian(), "lucia")
                        .await
                        .map_err(|x| anyhow::anyhow!("{x:?}"))?;
                    page.push(t.elapsed().as_millis());
                    shown.0 = got["events"].as_array().map_or(0, Vec::len);
                    let t = std::time::Instant::now();
                    let got = e
                        .tool(
                            "list_genome_comparisons",
                            json!({"profile": "lucia", "view": "events", "limit": 100}),
                        )
                        .await?;
                    agent.push(t.elapsed().as_millis());
                    shown.1 = got["data"]["items"].as_array().map_or(0, Vec::len);
                }
                page.sort_unstable();
                agent.sort_unstable();
                println!(
                    "TIME {what} | page {page:?} ms, {} lines | agent {agent:?} ms, {} lines",
                    shown.0, shown.1
                );
                anyhow::ensure!(shown.0 >= lines / 2 && shown.1 > 0, "nothing measured: {shown:?}");
                for jit in ["on", "off"] {
                    sqlx::query(sqlx::AssertSqlSafe(format!("set jit = {jit}")))
                        .execute(&mut *c)
                        .await?;
                    let plan: Vec<String> =
                        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("explain (analyze) {}", page_sql())))
                            .bind(lucia)
                            .fetch_all(&mut *c)
                            .await?;
                    let ms = plan.iter().find_map(|l| {
                        l.strip_prefix("Execution Time: ")?
                            .split(' ')
                            .next()?
                            .parse::<f64>()
                            .ok()
                    });
                    let ms = ms.unwrap_or_default();
                    let compile = plan
                        .iter()
                        .find(|l| l.contains("Timing: "))
                        .cloned()
                        .unwrap_or_default();
                    println!("QUERY {what} | jit {jit} | {ms} ms | {}", compile.trim());
                    if facts == 214 && ms > slowest.0 {
                        slowest = (ms, format!("{what}, jit {jit}\n{}", plan.join("\n")));
                    }
                }
                sqlx::query("reset jit").execute(&mut *c).await?;
            }
        }
    }
    for line in slowest.1.lines().take(90) {
        println!("PLAN {}", line.chars().take(230).collect::<String>());
    }
    Ok(())
}

const CALLS: &str = r#"
set session_replication_role = replica;
truncate genome_event, genome_finding, genome_dataset, clinvar_carried, clinvar_withdrawn_baseline, genome_finding_withdrawal cascade;
insert into genome_dataset (id, profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, owngenome_version, db_versions, src_id, vcf_blob) values ('00000000-0000-0000-0000-000000000001','{person}','S','wgs','x',decode(md5('1'),'hex'),'\x00','x','{}','src_speed1','\x01');
insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, carrier, sensitive, adult_onset, src_id, fact)
 select '00000000-0000-0000-0000-000000000001','{person}','f_'||lpad(to_hex(i),16,'0'),'pgx','G'||i%60,'E1','high',i%10=0,false,false,'src_made6_'||i,jsonb_build_object('summary',repeat('A made-up result. ',20),'variants',(select jsonb_agg(jsonb_build_object('chrom','chr'||(1+i%22),'pos',i*1000+v*10,'ref','G','alt','A','genotype',jsonb_build_object('call_state','alt'))) from generate_series(0,2) v)) from generate_series(1,1000) i;
insert into genome_event (profile_id,dataset_id,variation_id,kind,gene,sensitive,adult_onset,carrier,old,new,release_to,alerted,chrom,pos,ref_allele,alt_allele,fact_id)
 select '{person}','00000000-0000-0000-0000-000000000001',n,'upgraded_to_plp','G'||n%60,false,false,false,'{}','{}','2026-10-01',true,(1+n%22)::text,n*1000+case when n%50=0 then 0 else 5 end,'G','A',case when n%50=1 then 'f_'||lpad(to_hex(1+n%1000),16,'0') end from generate_series(1,5000) n;
insert into genome_finding_withdrawal (profile_id,fact_id,reason,withdrawn_at) values ('{person}','f_'||lpad(to_hex(1),16,'0'),'x',now()-interval '1 day');
insert into review_item (household_id, profile_id, kind, ref_table, ref_id, reasons, payload)
 select p.household_id, e.profile_id, 'genome_reinterpretation', 'genome_event', e.id, '{clinvar_change}', jsonb_build_object('event_id', e.id, 'withheld', false, 'unconfirmed', false, 'summary', 'x', 'summary_en', 'x', 'release_from', '2026-09-28', 'release_to', '2026-10-01')
 from genome_event e join profile p on p.id = e.profile_id where e.variation_id <= 200 or e.variation_id % 50 < 2 and e.variation_id <= 2500;
set session_replication_role = origin;
"#;

/// A year of lines that only the raw calls bring, one in fifty with a result at its variant, and 296 open alerts.
#[tokio::test]
async fn how_long_a_year_of_raw_calls_takes() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    sqlx::query(
        "insert into src (id, profile_id, kind, actor_kind) values ('src_speed1', $1, 'genome_facts', 'system')",
    )
    .bind(lucia)
    .execute(&e.db.pool)
    .await?;
    let mut c = e.db.pool.acquire().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(CALLS.replace("{person}", &lucia.to_string())))
        .execute(&mut *c)
        .await?;
    for stats in [false, true] {
        if stats {
            sqlx::raw_sql("analyze").execute(&mut *c).await?;
        }
        for (reader, age) in [("minor", 8), ("adult", 30)] {
            e.born("lucia", age).await?;
            for n in 0..3 {
                let t = std::time::Instant::now();
                let got = events(&e.rt, &e.guardian(), "lucia")
                    .await
                    .map_err(|x| anyhow::anyhow!("{x:?}"))?;
                let (page, lines) = (t.elapsed().as_millis(), got["events"].as_array().map_or(0, Vec::len));
                let t = std::time::Instant::now();
                let args = json!({"profile": "lucia", "view": "events", "limit": 100});
                let got = e.tool("list_genome_comparisons", args).await?;
                let (agent, items) = (
                    t.elapsed().as_millis(),
                    got["data"]["items"].as_array().map_or(0, Vec::len),
                );
                let t = std::time::Instant::now();
                let uri = "/api/review?status=open&profile=lucia&kind=genome_reinterpretation";
                let (status, list) = e.app("alex", None, uri).await?;
                let inbox = t.elapsed().as_millis();
                let open = list["open_by_kind"]["genome_reinterpretation"].clone();
                println!(
                    "YEAR statistics {stats} {reader} {n} | page {page} ms, {lines} lines | agent {agent} ms, {items} | inbox {inbox} ms, {open} alerts, {status}"
                );
            }
        }
    }
    Ok(())
}

/// Every repeat of each case, with the statistics that the tables have at that time. OH_CASES: never, auto, analysed.
#[tokio::test]
async fn every_repeat() -> R {
    let cases = std::env::var("OH_CASES").unwrap_or_default();
    let (what, jit) = (
        std::env::var("OH_WHAT").unwrap_or_default(),
        std::env::var("OH_JIT").unwrap_or_default(),
    );
    for case in cases.split(',') {
        let e = env().await?;
        let lucia = e.fam.profile("lucia");
        sqlx::query(
            "insert into src (id, profile_id, kind, actor_kind) values ('src_speed1', $1, 'genome_facts', 'system')",
        )
        .bind(lucia)
        .execute(&e.db.pool)
        .await?;
        let mut c = e.db.pool.acquire().await?;
        let shown: String = sqlx::query_scalar("select current_setting('jit')")
            .fetch_one(&mut *c)
            .await?;
        let tables = [
            "genome_event",
            "genome_finding",
            "genome_dataset",
            "review_item",
            "genome_finding_withdrawal",
            "clinvar_carried",
            "clinvar_withdrawn_baseline",
            "document",
            "profile",
        ];
        if case != "auto" {
            for t in tables {
                let sql = format!("alter table {t} set (autovacuum_enabled = off)");
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&mut *c).await?;
            }
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(sized().replace("{person}", &lucia.to_string())))
            .execute(&mut *c)
            .await?;
        if case == "analysed" {
            sqlx::raw_sql("analyze").execute(&mut *c).await?;
        }
        let loaded = std::time::Instant::now();
        let stats = "select coalesce(string_agg(relname, '+' order by relname), 'none') from pg_stat_user_tables \
                     where (last_autoanalyze is not null or last_analyze is not null) \
                     and relname in ('genome_event', 'genome_finding', 'review_item')";
        for (reader, age) in [("minor", 8), ("adult", 30)] {
            e.born("lucia", age).await?;
            let mut n = 0;
            // with autovacuum on, until two repeats after all three tables have statistics
            let mut after = 0;
            while n < 6 || (case == "auto" && after < 2 && loaded.elapsed().as_secs() < 1500) {
                let known: String = sqlx::query_scalar(stats).fetch_one(&mut *c).await?;
                if known.matches('+').count() == 2 {
                    after += 1;
                }
                let at = loaded.elapsed().as_secs();
                let t = std::time::Instant::now();
                let got = events(&e.rt, &e.guardian(), "lucia")
                    .await
                    .map_err(|x| anyhow::anyhow!("{x:?}"))?;
                let (page, lines) = (t.elapsed().as_millis(), got["events"].as_array().map_or(0, Vec::len));
                let t = std::time::Instant::now();
                let uri = "/api/review?status=open&profile=lucia&kind=genome_reinterpretation";
                let (status, list) = e.app("alex", None, uri).await?;
                let inbox = t.elapsed().as_millis();
                let open = list["open_by_kind"]["genome_reinterpretation"].clone();
                let then: String = sqlx::query_scalar(stats).fetch_one(&mut *c).await?;
                println!(
                    "REP {what} | set jit {jit} is {shown} | {case} | {reader} | {n} | at {at} s | statistics {known} -> {then} | page {page} ms, {lines} lines | inbox {inbox} ms, {open} alerts, {status}"
                );
                n += 1;
                if case == "auto" && after == 0 && page + inbox < 5000 {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
        }
    }
    Ok(())
}

/// The data of `every_repeat`; OH_TENTH=1: a tenth of the findings, lines and alerts.
fn sized() -> String {
    let mut data = CALLS.to_string();
    if std::env::var("OH_TENTH").as_deref() == Ok("1") {
        for (from, to) in [
            ("generate_series(1,1000)", "generate_series(1,100)"),
            ("generate_series(1,5000)", "generate_series(1,500)"),
            ("n%1000", "n%100"),
            ("e.variation_id <= 200 ", "e.variation_id <= 20 "),
            ("e.variation_id <= 2500", "e.variation_id <= 250"),
        ] {
            assert_eq!(data.matches(from).count(), 1, "{from}");
            data = data.replace(from, to);
        }
    }
    data
}
