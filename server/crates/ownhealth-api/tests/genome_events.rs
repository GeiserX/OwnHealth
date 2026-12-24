//! REST: `GET /profiles/{p}/genome/events`, the ClinVar diff's history, gated per reader. All data
//! is synthetic.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ownhealth_api::routes::genome::events::events;
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, PrincipalKind, scope_set};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{clinvar, synthetic};
use serde_json::{Value, json};
use tower::ServiceExt;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
    fam: Family,
    /// Alex's genome-facts document.
    doc: uuid::Uuid,
}

const HEAD: &str = "##fileformat=VCFv4.1\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n";

/// Two releases: APOE (sensitive) and CFTR change between them; Alex carries both sites.
fn releases(dir: &std::path::Path) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf)> {
    let row = |pos: &str, sig: &str, rev: &str| -> String {
        let (chrom, p, vid, r, a, gene) = match pos {
            "apoe" => ("19", 44908684, 17864, "T", "C", "APOE"),
            _ => ("7", 117559590, 7105, "ATCT", "A", "CFTR"),
        };
        format!("{chrom}\t{p}\t{vid}\t{r}\t{a}\t.\t.\tCLNREVSTAT={rev};CLNSIG={sig};GENEINFO={gene}:1\n")
    };
    let one = dir.join("one.vcf");
    let two = dir.join("two.vcf");
    std::fs::write(
        &one,
        format!(
            "##fileDate=20261005\n{HEAD}{}{}",
            row("cftr", "Pathogenic", "reviewed_by_expert_panel"),
            row("apoe", "risk_factor", "no_assertion_criteria_provided")
        ),
    )?;
    std::fs::write(
        &two,
        format!(
            "##fileDate=20261012\n{HEAD}{}{}",
            row("cftr", "Uncertain_significance", "criteria_provided,_single_submitter"),
            row("apoe", "Pathogenic", "criteria_provided,_single_submitter")
        ),
    )?;
    Ok((one, two))
}

async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = false;
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let raw = synthetic::alex_raw_files()?;
    let (facts, att) = synthetic::with_files(
        &synthetic::alex_facts(),
        &rt.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    let (doc, _) = synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        fam.profile("alex"),
        &facts,
        &att,
        "g.json",
        Some("2026-10-03T09:00:00Z".parse()?),
    )
    .await?;
    // Carmen, whom Alex cares for without read:genome, carries the same CFTR site.
    let mut carmen = synthetic::alex_facts();
    carmen["subject"]["sample_id"] = serde_json::json!("CO-01");
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        fam.profile("carmen"),
        &carmen,
        &[],
        "c.json",
        None,
    )
    .await?;
    drop(c);
    let (one, two) = releases(dir.path())?;
    for r in [one, two] {
        clinvar::diff_release(&db.pool, &rt.blobs, &r).await?;
    }
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    Ok(Env {
        db,
        dir,
        rt,
        app,
        fam,
        doc,
    })
}

impl Env {
    async fn get(&self, slug: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
        self.send(slug, Request::get(uri), Body::empty()).await
    }

    async fn post(&self, slug: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
        let req = Request::post(uri).header("content-type", "application/json");
        self.send(slug, req, Body::from(body.to_string())).await
    }

    async fn send(
        &self,
        slug: &str,
        req: axum::http::request::Builder,
        body: Body,
    ) -> anyhow::Result<(StatusCode, Value)> {
        let mut c = self.db.pool.acquire().await?;
        let secret =
            sessions::create_session_with(&mut c, self.fam.user(slug), None, None, "passkey", Some(false)).await?;
        let req = req
            .header("cookie", format!("{}={secret}", sessions::COOKIE))
            .body(body)?;
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let body = to_bytes(res.into_body(), 1 << 24).await?;
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    fn token(&self, scopes: &[&str]) -> Principal {
        let mut p = Principal::session(self.fam.user("alex"), self.fam.household_id);
        p.kind = PrincipalKind::Token;
        p.scopes = scope_set(scopes);
        p.token_label = Some("test agent".into());
        p
    }
}

fn genes(body: &Value) -> Vec<String> {
    body["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| e["gene"].as_str().unwrap_or("-").to_string())
        .collect()
}

#[tokio::test]
async fn the_reader_gate_decides_whether_an_event_is_named() -> R {
    let e = env().await?;
    assert!(e.dir.path().exists());
    // The sensitive switch is off: APOE reads as a withheld result, CFTR is named.
    let (status, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(genes(&body), vec!["CFTR", "-"], "{body}");
    assert_eq!(body["withheld"]["sensitive"], 1);
    let hidden = &body["events"][1];
    assert_eq!(hidden["withheld"], "sensitive");
    assert_eq!(hidden["text"]["en"], "A withheld result changed in ClinVar.");
    assert_eq!(
        hidden["text"]["es"],
        "Ha cambiado en ClinVar un resultado que está oculto."
    );
    for leak in ["APOE", "17864", "upgraded", "Pathogenic"] {
        assert!(!hidden.to_string().contains(leak), "{leak} in {hidden}");
    }
    // Nothing but the release window, the chip flag and the generic text: not even whether it alerted,
    // which would narrow the change to an upgrade, a shown downgrade or an SF gene.
    for key in ["dataset_id", "kind", "gene", "variation_id", "old", "new", "alerted"] {
        assert!(hidden.get(key).is_none(), "{key} in {hidden}");
    }
    let cftr = &body["events"][0];
    assert_eq!(cftr["dataset_id"], body["datasets"][0]["id"]);
    assert_eq!(cftr["kind"], "downgraded_from_plp");
    assert_eq!(cftr["new"]["class"], "vus");
    assert_eq!(cftr["release_from"], "2026-10-05");
    assert_eq!(cftr["alerted"], true);

    // Switch on: the owner sees the APOE event named.
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(e.fam.profile("alex"))
        .execute(&e.db.pool)
        .await?;
    let (_, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(genes(&body), vec!["CFTR", "APOE"], "{body}");
    assert!(
        body["events"][1]["text"]["es"]
            .as_str()
            .is_some_and(|s| s.contains("APOE") && s.contains("Antes: otro tipo de clasificación")),
        "{body}"
    );

    // An agent needs the agents switch and read:sensitive too; without them APOE stays withheld.
    let agent = events(&e.rt, &e.token(&["read:genome"]), "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(genes(&agent), vec!["CFTR", "-"]);
    // Without read:genome nothing is answered.
    let refused = events(&e.rt, &e.token(&["read:labs"]), "alex").await;
    assert!(refused.is_err());

    // Every read wrote one audit row with ids only.
    let audits: Vec<(Option<String>, Option<Value>)> = sqlx::query_as(
        "select tool, withheld from audit_event where profile_id = $1 and resource_type = 'genome_event' order by id",
    )
    .bind(e.fam.profile("alex"))
    .fetch_all(&e.db.pool)
    .await?;
    assert_eq!(audits.len(), 3);
    assert_eq!(audits[0].0.as_deref(), Some("GET /api/profiles/{p}/genome/events"));
    Ok(())
}

#[tokio::test]
async fn a_minor_s_events_are_withheld_by_the_minor_rule() -> R {
    let e = env().await?;
    let mut c = e.db.pool.acquire().await?;
    synthetic::seed_genome(
        &mut c,
        &e.rt.blobs,
        e.fam.household_id,
        e.fam.profile("lucia"),
        &synthetic::lucia_facts(),
        &[],
        "l.json",
        None,
    )
    .await?;
    drop(c);
    let (_, two) = releases(e.dir.path())?;
    let three = e.dir.path().join("three.vcf");
    std::fs::write(
        &three,
        std::fs::read_to_string(two)?.replace("20261012", "20261019").replace(
            "CLNREVSTAT=criteria_provided,_single_submitter;CLNSIG=Uncertain_significance",
            "CLNREVSTAT=criteria_provided,_single_submitter;CLNSIG=Benign",
        ),
    )?;
    clinvar::diff_release(&e.db.pool, &e.rt.blobs, &three).await?;
    // Lucía's first run against her facts: CFTR P -> benign, APOE risk factor -> P.
    let (status, body) = e.get("alex", "/api/profiles/lucia/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    // both are on file, and the list does not say so
    let stored: i64 = sqlx::query_scalar("select count(*) from genome_event where profile_id = $1")
        .bind(e.fam.profile("lucia"))
        .fetch_one(&e.db.pool)
        .await?;
    assert_eq!(stored, 2);
    assert_eq!(body["withheld"], json!({"sensitive": 0, "minor_rule": 1}), "{body}");
    assert_eq!(body["events"], json!([]));
    assert!(!body.to_string().contains("CFTR") && !body.to_string().contains("APOE"));
    Ok(())
}

/// An older ClinVar change without a stored site stays in the list when its finding is withdrawn (#514). The
/// sensitive and minor rules still hold for it: an adult's reader who may not see the gene learns only that a
/// withheld result changed, and a child's list does not show that there is a change (#561).
#[tokio::test]
async fn a_change_without_a_site_stays_withheld_after_its_finding_is_withdrawn() -> R {
    let e = env().await?;
    let (alex, lucia) = (e.fam.profile("alex"), e.fam.profile("lucia"));
    let mut c = e.db.pool.acquire().await?;
    let facts = synthetic::lucia_facts();
    let sample = facts["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let call = synthetic::VcfRow::new("chr19", 44908684, "T", "C", "0/1");
    let raw = vec![(
        "calls_vcf".to_string(),
        synthetic::write_vcf(&format!("{sample}.vcf.gz"), &[call], &sample)?,
    )];
    let (facts, att) = synthetic::with_files(&facts, &e.rt.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
    synthetic::seed_genome(
        &mut c,
        &e.rt.blobs,
        e.fam.household_id,
        lucia,
        &facts,
        &att,
        "l.json",
        None,
    )
    .await?;
    // No event of this version, and no site on file for the older one.
    for table in [
        "genome_event",
        "clinvar_carried",
        "clinvar_withdrawn_baseline",
        "clinvar_finding_baseline",
        "clinvar_finding_state",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("delete from {table}")))
            .execute(&mut *c)
            .await?;
    }
    for p in [alex, lucia] {
        let inserted = sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted) \
             select profile_id, id, 17864, 'upgraded_to_plp', 'APOE', true, false, false, '{}'::jsonb, \
             '{\"class\":\"plp\",\"significance\":\"Pathogenic\",\"stars\":1}'::jsonb, \
             '2026-09-21', '2026-09-28', true from genome_dataset \
             where profile_id = $1 and status = 'current' and vcf_blob is not null",
        )
        .bind(p)
        .execute(&mut *c)
        .await?;
        assert_eq!(inserted.rows_affected(), 1);
        let apoe: Vec<String> = sqlx::query_scalar(
            "select fact_id from genome_finding where profile_id = $1 and gene = 'APOE' and status = 'current'",
        )
        .bind(p)
        .fetch_all(&mut *c)
        .await?;
        assert!(!apoe.is_empty());
        for f in &apoe {
            ownhealth_genome::withdrawal::withdraw(&mut c, p, f, "a lab artefact", None).await?;
        }
    }
    // The agents switch is on, so only the missing read:sensitive holds the gene back from the agent.
    sqlx::query("update profile set genome_sensitive_agents = true where id = $1")
        .bind(alex)
        .execute(&mut *c)
        .await?;
    drop(c);
    let (_, owner) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    let agent = events(&e.rt, &e.token(&["read:genome"]), "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (_, guardian) = e.get("alex", "/api/profiles/lucia/genome/events").await?;
    for (body, who) in [(&owner, "owner"), (&agent, "agent")] {
        assert_eq!(genes(body), vec!["-"], "{who}: {body}");
        let ev = &body["events"][0];
        assert_eq!(ev["withheld"], "sensitive", "{ev}");
        for key in ["dataset_id", "kind", "gene", "variation_id", "old", "new", "alerted"] {
            assert!(ev.get(key).is_none(), "{key} in {ev}");
        }
        for leak in ["APOE", "17864", "upgraded", "Pathogenic"] {
            assert!(!ev.to_string().contains(leak), "{leak} in {ev}");
        }
    }
    // The child's change is still on file, and the answer is the one of a child with nothing to hide.
    let stored: i64 = sqlx::query_scalar("select count(*) from genome_event where profile_id = $1")
        .bind(lucia)
        .fetch_one(&e.db.pool)
        .await?;
    assert_eq!(stored, 1);
    assert_eq!(guardian["events"], json!([]), "{guardian}");
    assert_eq!(
        guardian["withheld"],
        json!({"sensitive": 0, "minor_rule": 1}),
        "{guardian}"
    );
    assert_eq!(leaked_word(&guardian.to_string()), None, "{guardian}");
    Ok(())
}

fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True when `needle` appears in `haystack` as a whole token (neither adjacent character is
/// alphanumeric or `_`), so a real leak anywhere in serialized JSON is caught while digit runs
/// inside timestamps or identifiers are ignored.
fn contains_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(start, _)| {
        let before_ok = haystack[..start].chars().next_back().is_none_or(|c| !is_token_char(c));
        let after_ok = haystack[start + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_token_char(c));
        before_ok && after_ok
    })
}

/// The first word in `text` that would tell a reader without genome access what changed, if any.
/// Gene symbols and event kinds can sit inside a longer field name (`is_upgraded_to_plp`), so they
/// count anywhere. The numeric ClinVar ids also occur inside timestamps and other identifiers, so
/// they count only as whole tokens.
fn leaked_word(text: &str) -> Option<&'static str> {
    ["CFTR", "APOE"]
        .into_iter()
        .chain(clinvar::EVENT_KINDS)
        .find(|word| text.contains(word))
        .or_else(|| ["7105", "17864"].into_iter().find(|id| contains_token(text, id)))
}

#[test]
fn an_event_kind_inside_a_longer_field_name_is_a_leak() {
    for kind in clinvar::EVENT_KINDS {
        let body = format!(r#"{{"is_{kind}":true}}"#);
        assert_eq!(leaked_word(&body), Some(kind), "expected {kind} to be caught in {body}");
    }
    let benign = r#"{"items":[{"id":"abc7105def","created_at":"2026-12-20T05:49:48.710541Z","ts2":"2026-12-20T05:49:48.0017864Z"}]}"#;
    assert_eq!(leaked_word(benign), None);
}

#[test]
fn genome_leak_token_check_catches_real_leaks_and_ignores_timestamps() {
    let benign = r#"{"items":[{"id":"abc7105def","created_at":"2026-12-20T05:49:48.710541Z","ts2":"2026-12-20T05:49:48.0017864Z"}]}"#;
    for leak in ["CFTR", "7105", "APOE", "17864"] {
        assert!(!contains_token(benign, leak), "unexpected match for {leak}");
    }
    for (body, leak) in [
        (r#"{"summary":"CFTR variant reclassified"}"#, "CFTR"),
        (r#"{"variation_id":7105}"#, "7105"),
        (r#"{"variation_id":"7105"}"#, "7105"),
        (r#"{"summary":"APOE (17864) changed"}"#, "APOE"),
        (r#"{"summary":"APOE (17864) changed"}"#, "17864"),
    ] {
        assert!(contains_token(body, leak), "expected {leak} to be caught in {body}");
    }
    for kind in clinvar::EVENT_KINDS {
        let body = format!(r#"{{"kind":"{kind}"}}"#);
        assert!(contains_token(&body, kind), "expected {kind} to be caught in {body}");
    }
}

#[tokio::test]
async fn a_caregiver_without_read_genome_sees_no_gene_in_the_review_queue() -> R {
    let e = env().await?;
    let (status, body) = e.get("alex", "/api/profiles/carmen/genome/events").await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = e
        .get(
            "alex",
            "/api/review?status=open&profile=carmen&kind=genome_reinterpretation",
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().cloned().unwrap_or_default();
    assert!(!items.is_empty(), "{body}");
    // Nor which way the class moved: that alone would say Carmen carries a pathogenic variant.
    let leak = leaked_word(&body.to_string());
    assert_eq!(leak, None, "{leak:?} in {body}");
    // The single-item view says no more than the list.
    for item in &items {
        let id = item["id"].as_str().unwrap_or_default();
        let (status, one) = e.get("alex", &format!("/api/review/{id}")).await?;
        assert_eq!(status, StatusCode::OK, "{one}");
        let leak = leaked_word(&one.to_string());
        assert_eq!(leak, None, "{leak:?} in {one}");
    }
    Ok(())
}

#[tokio::test]
async fn retracting_the_genome_hides_its_events_and_dismisses_its_alerts() -> R {
    let e = env().await?;
    let open = "/api/review?status=open&profile=alex&kind=genome_reinterpretation";
    let (_, before) = e.get("alex", open).await?;
    assert!(
        !before["items"].as_array().cloned().unwrap_or_default().is_empty(),
        "{before}"
    );
    let (status, body) = e
        .post(
            "alex",
            &format!("/api/documents/{}/retract", e.doc),
            serde_json::json!({"reason": "another person's file"}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"], json!([]), "{body}");
    assert_eq!(body["datasets"], json!([]), "{body}");
    let (_, after) = e.get("alex", open).await?;
    assert_eq!(after["items"], serde_json::json!([]), "{after}");
    Ok(())
}

/// Alex has a second genome file that shows the same changes. Retracting the first file moves its
/// open alerts to the second file's events instead of dismissing them.
#[tokio::test]
async fn retracting_one_genome_file_keeps_the_alerts_another_file_still_shows() -> R {
    let e = env().await?;
    let mut c = e.db.pool.acquire().await?;
    let mut second = synthetic::alex_facts();
    second["subject"]["sample_id"] = serde_json::json!("AR-02");
    let (second_doc, _) = synthetic::seed_genome(
        &mut c,
        &e.rt.blobs,
        e.fam.household_id,
        e.fam.profile("alex"),
        &second,
        &[],
        "g2.json",
        None,
    )
    .await?;
    drop(c);
    let (_, two) = releases(e.dir.path())?;
    clinvar::diff_release(&e.db.pool, &e.rt.blobs, &two).await?;
    let open = "/api/review?status=open&profile=alex&kind=genome_reinterpretation";
    let (_, before) = e.get("alex", open).await?;
    let n = before["items"].as_array().map_or(0, Vec::len);
    assert!(n > 0, "{before}");
    let (status, body) = e
        .post(
            "alex",
            &format!("/api/documents/{}/retract", e.doc),
            serde_json::json!({"reason": "another person's file"}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, after) = e.get("alex", open).await?;
    let items = after["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), n, "{after}");
    let docs: Vec<Option<uuid::Uuid>> = sqlx::query_scalar(
        "select document_id from review_item where kind = 'genome_reinterpretation' and status = 'open'",
    )
    .fetch_all(&e.db.pool)
    .await?;
    assert!(docs.iter().all(|d| *d != Some(e.doc)), "{docs:?}");
    assert!(docs.contains(&Some(second_doc)), "{docs:?}");
    Ok(())
}

/// A record new to ClinVar at a site the person carries, on a later run, reads "not in the previous
/// ClinVar release" as its before: the genome file does carry the variant, so "not reported in your
/// genome file" would be false there.
#[tokio::test]
async fn a_record_new_to_clinvar_reads_as_not_in_the_previous_release() -> R {
    let e = env().await?;
    let three = e.dir.path().join("three.vcf");
    std::fs::write(
        &three,
        format!(
            "##fileDate=20261019\n{HEAD}7\t117559590\t7105\tATCT\tA\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;\
             CLNSIG=Uncertain_significance;GENEINFO=CFTR:1\n7\t117559590\t990001\tATCT\tA\t.\t.\t\
             CLNREVSTAT=criteria_provided,_single_submitter;CLNSIG=Likely_benign;GENEINFO=CFTR:1\n"
        ),
    )?;
    clinvar::diff_release(&e.db.pool, &e.rt.blobs, &three).await?;
    let (status, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let new = body["events"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| x["kind"] == "new_assertion_on_carried_variant")
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        new["text"]["en"],
        "ClinVar's classification of a variant you carry in CFTR is now: benign or likely benign (1 star). \
         Before: not in the previous ClinVar release.",
        "{body}"
    );
    assert!(
        new["text"]["es"]
            .as_str()
            .is_some_and(|s| s.ends_with("Antes: sin registro en la versión anterior de ClinVar.")),
        "{body}"
    );
    Ok(())
}

/// Wait until `n` statements of this test's database wait on a lock.
async fn wait_for_lock_waits(pool: &sqlx::PgPool, n: i64) -> anyhow::Result<()> {
    for _ in 0..600 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await?;
        if waiting >= n {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("fewer than {n} statements ever waited on a lock")
}

#[tokio::test]
async fn a_retraction_during_a_comparison_still_dismisses_what_it_wrote() -> R {
    let e = env().await?;
    let three = e.dir.path().join("three.vcf");
    std::fs::write(
        &three,
        format!(
            "##fileDate=20261019\n{HEAD}7\t117559590\t7105\tATCT\tA\t.\t.\tCLNREVSTAT=reviewed_by_expert_panel;\
             CLNSIG=Pathogenic;GENEINFO=CFTR:1\n19\t44908684\t17864\tT\tC\t.\t.\t\
             CLNREVSTAT=criteria_provided,_single_submitter;CLNSIG=Pathogenic;GENEINFO=APOE:1\n"
        ),
    )?;
    // Hold the comparison of the third release just before it writes Alex's events, while it already
    // holds Alex's genome file; the file is retracted in that moment.
    let mut blocker = e.db.pool.begin().await?;
    sqlx::query("lock table genome_event in exclusive mode")
        .execute(&mut *blocker)
        .await?;
    let (pool, blobs) = (e.db.pool.clone(), e.rt.blobs.clone());
    let run = tokio::spawn(async move { clinvar::diff_release(&pool, &blobs, &three).await });
    wait_for_lock_waits(&e.db.pool, 1).await?;
    let uri = format!("/api/documents/{}/retract", e.doc);
    let retract = e.post("alex", &uri, serde_json::json!({"reason": "another person's file"}));
    let release = async {
        wait_for_lock_waits(&e.db.pool, 2).await?;
        blocker.commit().await?;
        anyhow::Ok(run.await??)
    };
    let ((status, body), r) = tokio::try_join!(retract, release)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(r.datasets.iter().any(|d| d.profile == "alex" && d.alerts > 0), "{r:?}");
    let (_, after) = e
        .get(
            "alex",
            "/api/review?status=open&profile=alex&kind=genome_reinterpretation",
        )
        .await?;
    assert_eq!(after["items"], serde_json::json!([]), "{after}");
    Ok(())
}

/// The history says which ClinVar release is in use, whether the weekly check is on, and where a
/// reclassified call is made again. The weekly check is one switch: on and off through the inbox API,
/// never deleted, and its local file is checked when saved.
#[tokio::test]
async fn the_history_names_the_release_in_use_and_the_weekly_switch() -> R {
    let e = env().await?;
    let (status, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["release"], "2026-10-12");
    assert_eq!(body["weekly"], false);
    assert_eq!(
        body["rerun"]["en"],
        "OwnGenome makes the call again with bin/og recheck --sample <name> --rerun."
    );
    assert_eq!(
        body["rerun"]["es"],
        "OwnGenome lo obtiene de nuevo con bin/og recheck --sample <name> --rerun."
    );
    // Lucía has no genome: nothing compared yet.
    let (_, lucia) = e.get("alex", "/api/profiles/lucia/genome/events").await?;
    assert_eq!(lucia["release"], Value::Null, "{lucia}");
    assert_eq!(lucia["datasets"], json!([]), "{lucia}");

    let new = |config: Value| serde_json::json!({"kind": "clinvar", "label": "ClinVar", "config": config});
    let (status, bad) = e
        .post(
            "alex",
            "/api/inboxes",
            new(serde_json::json!({"path": "clinvar.vcf.gz"})),
        )
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    let (status, bad) = e
        .post(
            "alex",
            "/api/inboxes",
            new(serde_json::json!({"url": "http://mirror.example/clinvar.vcf.gz"})),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "plain http only on the person's network: {bad}"
    );
    let (status, src) = e.post("alex", "/api/inboxes", new(serde_json::json!({}))).await?;
    assert_eq!(status, StatusCode::CREATED, "{src}");
    assert_eq!(src["poll_seconds"], 7 * 24 * 3600);
    assert_eq!(src["profile_id"], Value::Null);
    let (_, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(body["weekly"], true);
    // One check per household: a second one would download the release twice a week and could
    // neither show in Settings nor be deleted.
    let (status, twice) = e.post("alex", "/api/inboxes", new(serde_json::json!({}))).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{twice}");
    let n: i64 = sqlx::query_scalar("select count(*) from source where kind = 'clinvar'")
        .fetch_one(&e.db.pool)
        .await?;
    assert_eq!(n, 1);

    let id = src["id"].as_str().unwrap_or_default();
    let (status, gone) = e
        .send("alex", Request::delete(format!("/api/inboxes/{id}")), Body::empty())
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{gone}");
    let req = Request::patch(format!("/api/inboxes/{id}")).header("content-type", "application/json");
    let (status, off) = e
        .send(
            "alex",
            req,
            Body::from(serde_json::json!({"enabled": false}).to_string()),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{off}");
    let (_, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(body["weekly"], false);
    Ok(())
}

#[tokio::test]
async fn comparison_status_covers_each_retained_dataset() -> R {
    let e = env().await?;
    let profile = e.fam.profile("alex");
    let mut conn = e.db.pool.acquire().await?;
    // The newer import of the same sample supersedes the compared VCF. It has its own state.
    let mut facts = synthetic::alex_facts();
    facts["provenance"]["db_versions"]["clinvar"] = json!("2026-10-10");
    let (replacement, _) = synthetic::seed_genome(
        &mut conn,
        &e.rt.blobs,
        e.fam.household_id,
        profile,
        &facts,
        &[],
        "replacement.json",
        Some("2026-10-13T09:00:00Z".parse()?),
    )
    .await?;
    let mut facts_only = synthetic::alex_facts();
    facts_only["subject"]["sample_id"] = json!("TEST-FACTS-ONLY");
    let (facts_only_doc, _) = synthetic::seed_genome(
        &mut conn,
        &e.rt.blobs,
        e.fam.household_id,
        profile,
        &facts_only,
        &[],
        "facts-only.json",
        Some("2026-10-14T09:00:00Z".parse()?),
    )
    .await?;
    let mut wes = synthetic::alex_facts();
    wes["subject"]["sample_id"] = json!("TEST-EXOME");
    wes["assay"]["type"] = json!("wes");
    let (exome, _) = synthetic::seed_genome(
        &mut conn,
        &e.rt.blobs,
        e.fam.household_id,
        profile,
        &wes,
        &[],
        "exome.json",
        Some("2026-10-15T09:00:00Z".parse()?),
    )
    .await?;
    // Seed the persisted results. The comparison job's state transitions have their own tests.
    sqlx::query(
        "update genome_dataset set clinvar_state = 'failed', clinvar_basis = 'facts_only', \
         clinvar_compared = '2026-10-05', clinvar_error = 'fixture-only diagnostic' where document_id = $1",
    )
    .bind(facts_only_doc)
    .execute(&mut *conn)
    .await?;
    sqlx::query("update genome_dataset set clinvar_state = 'unsupported' where document_id = $1")
        .bind(exome)
        .execute(&mut *conn)
        .await?;

    let uri = "/api/profiles/alex/genome/events";
    let (status, body) = e.get("alex", uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let datasets = body["datasets"].as_array().expect("datasets array");
    let [unsupported, failed, awaiting, compared] = datasets.as_slice() else {
        anyhow::bail!("expected four retained datasets: {body}");
    };
    assert_eq!(unsupported["state"], "unsupported");
    assert_eq!(unsupported["assay"], "wes");
    assert_eq!(unsupported["last_compared_release"], Value::Null);
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["basis"], "facts_only");
    assert_eq!(failed["last_compared_release"], "2026-10-05");
    assert_eq!(awaiting["state"], "awaiting_comparison");
    assert_eq!(awaiting["last_compared_release"], Value::Null);
    assert_eq!(awaiting["facts_release"], "2026-10-10");
    assert_eq!(awaiting["basis"], Value::Null);
    assert_eq!(awaiting["lifecycle"], "current");
    assert_eq!(compared["state"], "compared");
    assert_eq!(compared["lifecycle"], "superseded");
    assert_eq!(compared["basis"], "vcf");
    assert_eq!(compared["last_compared_release"], "2026-10-12");
    assert_eq!(compared["imported_at"], "2026-10-03T09:00:00+00:00");
    assert!(compared["src"].as_str().is_some_and(|src| !src.is_empty()));
    assert_eq!(body["release"], "2026-10-05");
    assert_eq!(body["events"][0]["dataset_id"], compared["id"]);
    assert!(body["events"][1].get("dataset_id").is_none());
    for marker in [
        "fixture-only diagnostic",
        "TEST-FACTS-ONLY",
        "g.json",
        "replacement.json",
    ] {
        assert!(!body.to_string().contains(marker), "{marker} leaked");
    }

    // Simulate both removal paths. Historical rows for retracted sources disappear with their events.
    sqlx::query("update genome_dataset set status = 'retracted' where document_id = $1")
        .bind(facts_only_doc)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update document set status = 'retracted' where id = any($1)")
        .bind([replacement, e.doc].as_slice())
        .execute(&mut *conn)
        .await?;
    let (status, after) = e.get("alex", uri).await?;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["datasets"], json!([unsupported]));
    assert_eq!(after["events"], json!([]));
    assert_eq!(after["release"], Value::Null);
    Ok(())
}

#[test]
fn comparison_wording_covers_the_language_registry() -> R {
    let words: Value = serde_json::from_str(include_str!("../../../../ui/src/routes/genome/comparison-words.json"))?;
    let keys = words["en"].as_object().expect("English comparison wording");
    for lang in ownhealth_core::langs::LANGS {
        let texts = words[lang].as_object().expect("localized comparison wording");
        assert!(texts.keys().eq(keys.keys()), "incomplete wording for {lang}");
        assert!(texts.values().all(|v| v.as_str().is_some_and(|s| !s.is_empty())));
    }
    let violations = ownhealth_rules::wording::lint(&words, &[]);
    assert!(violations.is_empty(), "{violations:?}");
    Ok(())
}

/// A finding the person withdrew takes its ClinVar events out of the REST history too, and a restore
/// brings them back (`withdrawal.rs`).
#[tokio::test]
async fn a_withdrawn_finding_leaves_the_event_history() -> R {
    let e = env().await?;
    let alex = e.fam.profile("alex");
    let mut c = e.db.pool.acquire().await?;
    let fact_id: String = sqlx::query_scalar(
        "select fact_id from genome_finding where profile_id = $1 and gene = 'CFTR' and status = 'current' limit 1",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    let (_, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert!(genes(&body).contains(&"CFTR".to_string()), "{body}");
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &fact_id, "a lab artefact", None).await?;
    let (status, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!genes(&body).contains(&"CFTR".to_string()), "{body}");
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .unwrap_or_default();
    ownhealth_genome::withdrawal::restore(&mut c, alex, &fact_id, wid, None).await?;
    let (_, body) = e.get("alex", "/api/profiles/alex/genome/events").await?;
    assert!(genes(&body).contains(&"CFTR".to_string()), "{body}");
    Ok(())
}
