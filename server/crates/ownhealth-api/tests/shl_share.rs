//! SMART Health Links shared from the instance (migration 1270, routes/shl.rs): a link opens a scoped
//! IPS for an outside client, holds its passcode limit under parallel attempts, stops at revoke and
//! expiry, logs every answer, and stores neither the key nor the plaintext. Only the owner or a
//! guardian shares, in a browser session. Each test runs on its own throwaway database with the
//! synthetic Rivera family.

#[path = "auth_support.rs"]
mod support;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ownhealth_api::routes::shl::{ATTEMPTS, RATE_PER_HOUR};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use ownhealth_core::access::{scope_set, set_grant, set_locks, today_utc};
use ownhealth_core::demo::{DEMO_HOUSEHOLD, seed_demo};
use ownhealth_core::jobs::JobContext;
use ownhealth_core::jose;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use serde_json::{Value, json};
use support::{Client, Env, Resp};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

const SHARE: &str = "https://share.rivera.test";
/// Obviously fake test passcodes.
const PIN: &str = "test-pin-1234";
const WRONG: &str = "test-pin-0000";
/// The content type of a link's file, as viewers compare it.
const FHIR_JSON: &str = "application/fhir+json";

async fn env() -> anyhow::Result<Env> {
    let mut env = Env::new(true).await?;
    env.settings.share_url = Some(SHARE.into());
    Ok(env)
}

/// The link's payload ("Construct a SMART Health Link Payload").
fn payload(shlink: &str) -> anyhow::Result<Value> {
    let b64 = shlink
        .strip_prefix("shlink:/")
        .ok_or_else(|| anyhow::anyhow!("no shlink:/ prefix: {shlink}"))?;
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(b64)?)?)
}

/// The request path of a URL on the share host.
fn path_of(url: &str) -> String {
    url.strip_prefix(SHARE).unwrap_or(url).to_string()
}

fn key_of(p: &Value) -> anyhow::Result<[u8; jose::KEY_LEN]> {
    let raw = URL_SAFE_NO_PAD.decode(p["key"].as_str().unwrap_or_default())?;
    raw.try_into().map_err(|_| anyhow::anyhow!("the key is not 32 bytes"))
}

/// A new link of profile `p`, made by a client with a fresh step-up: (the answer, the payload).
async fn share(c: &mut Client, p: &str, body: Value) -> anyhow::Result<(Value, Value)> {
    let r = c.post(&format!("/api/profiles/{p}/shl"), &body).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    let pl = payload(r.json["shlink"].as_str().unwrap_or_default())?;
    Ok((r.json, pl))
}

/// The manifest request of an outside client ("SMART Health Link Manifest Request").
async fn manifest(env: &Env, pl: &Value, passcode: Option<&str>) -> anyhow::Result<Resp> {
    let mut body = json!({"recipient": "Dr. Carmen Ortega, LabNorte"});
    if let Some(pc) = passcode {
        body["passcode"] = json!(pc);
    }
    let path = path_of(pl["url"].as_str().unwrap_or_default());
    env.anon().send(Method::POST, &path, Some(&body), &[]).await
}

/// The manifest's one file location.
fn location(r: &Resp) -> String {
    path_of(r.json["files"][0]["location"].as_str().unwrap_or_default())
}

/// The plaintext an outside client gets: manifest, then file, then the JWE opened with the key.
async fn open(env: &Env, pl: &Value, passcode: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let m = manifest(env, pl, passcode).await?;
    assert_eq!(m.status, StatusCode::OK, "{:?}", m.json);
    let f = env.anon().get(&location(&m)).await?;
    assert_eq!(f.status, StatusCode::OK, "{:?}", f.json);
    assert_eq!(f.header("content-type"), "application/jose");
    let jwe = String::from_utf8(f.bytes)?;
    let d = jose::decrypt(&key_of(pl)?, &jwe, 1 << 24).map_err(|e| anyhow::anyhow!("{e}"))?;
    // the JWE says the same type as the manifest (FHIRsmith and kill-the-clipboard compare them)
    assert_eq!(d.header["cty"], FHIR_JSON);
    Ok(d.plaintext)
}

/// The scheduler's context on the test database.
fn job_ctx(env: &Env) -> JobContext {
    JobContext::new(env.pool().clone(), Arc::new(env.settings.clone()), env.rt.blobs.clone())
}

/// (state, reason) of the link labelled `label` in a profile's list.
async fn state_of(c: &mut Client, p: &str, label: &str) -> anyhow::Result<(Value, Value)> {
    let r = c.get(&format!("/api/profiles/{p}/shl")).await?;
    let item = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["label"] == label)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no link {label}: {:?}", r.json))?;
    Ok((item["state"].clone(), item["reason"].clone()))
}

/// A condition of `profile` added the way a person adds one, tagged `sensitivity`.
async fn condition(env: &Env, profile: Uuid, text: &str, sensitivity: &[&str]) -> R {
    let record = RecordIn::from_json(
        "condition",
        json!({"profile_id": profile, "text": text, "verification_status": "confirmed", "sensitivity": sensitivity}),
    )?;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(profile),
        label: Some("synthetic test condition".into()),
        ..SrcIn::manual(None)
    });
    let mut c = env.pool().acquire().await?;
    add_record(&mut c, &record, &src, RecordOptions::new("person")).await?;
    Ok(())
}

/// The IPS a link of these categories carries today.
async fn ips(env: &Env, profile: Uuid, scopes: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut tx = env.pool().begin().await?;
    let out = ownhealth_ops::ips::build_link(&mut tx, profile, &scope_set(scopes), "en", today_utc()).await?;
    tx.commit().await?;
    Ok(out.to_bytes()?)
}

/// "SMART Health Link Manifest Request": the lifetime count of wrong passcodes holds even when the
/// guesses arrive in parallel. 20 wrong passcodes at once get exactly ATTEMPTS 401 answers, and
/// then the right passcode finds the link disabled.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn parallel_wrong_passcodes_never_exceed_the_attempt_limit() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({"passcode": PIN, "lang": "en"})).await?;
    assert_eq!(pl["flag"], "P");
    let path = path_of(pl["url"].as_str().unwrap_or_default());
    let mut tasks = Vec::new();
    for i in 0..20 {
        let mut c = env.anon();
        let path = path.clone();
        tasks.push(tokio::spawn(async move {
            let body = json!({"recipient": format!("guesser {i}"), "passcode": format!("{WRONG}-{i}")});
            c.send(Method::POST, &path, Some(&body), &[]).await
        }));
    }
    let mut remaining = BTreeSet::new();
    let (mut denied, mut gone) = (0, 0);
    for t in tasks {
        let r = t.await??;
        match r.status {
            StatusCode::UNAUTHORIZED => {
                denied += 1;
                remaining.insert(r.json["remainingAttempts"].as_i64().unwrap_or(-1));
            }
            StatusCode::NOT_FOUND => gone += 1,
            s => anyhow::bail!("{s}: {:?}", r.json),
        }
    }
    assert_eq!((denied, gone), (ATTEMPTS, 20 - ATTEMPTS));
    assert_eq!(remaining, (0..i64::from(ATTEMPTS)).collect::<BTreeSet<_>>());
    assert_eq!(manifest(&env, &pl, Some(PIN)).await?.status, StatusCode::NOT_FOUND);
    let logged = env
        .scalar_i64("select count(*) from shl_access where kind = 'passcode_wrong'")
        .await?;
    assert_eq!(logged, i64::from(ATTEMPTS));
    Ok(())
}

#[tokio::test]
async fn a_wrong_passcode_costs_one_attempt_and_a_missing_one_costs_none() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let r = manifest(&env, &pl, None).await?;
    assert_eq!(
        (r.status, r.json.clone()),
        (StatusCode::UNAUTHORIZED, json!({"remainingAttempts": ATTEMPTS}))
    );
    let r = manifest(&env, &pl, Some(WRONG)).await?;
    assert_eq!(r.json, json!({"remainingAttempts": ATTEMPTS - 1}));
    assert_eq!(r.header("access-control-allow-origin"), "*");
    // the right one opens it, and costs nothing either
    assert_eq!(manifest(&env, &pl, Some(PIN)).await?.status, StatusCode::OK);
    let r = manifest(&env, &pl, Some(WRONG)).await?;
    assert_eq!(r.json, json!({"remainingAttempts": ATTEMPTS - 2}));
    Ok(())
}

/// What a recipient decrypts is exactly the IPS of the link's categories: the creator's categories
/// minus the profile's locks (the owner's own too), never read:sensitive or a genome scope.
#[tokio::test]
async fn the_file_is_the_ips_of_the_link_s_categories_minus_the_profile_s_locks() -> R {
    ownhealth_ops::register();
    ownhealth_ingest_structured::register();
    let env = env().await?;
    assert!(seed_demo(env.pool(), &env.settings, &env.rt.blobs, false).await?);
    let (owner, profile): (Uuid, Uuid) = sqlx::query_as(
        "select g.user_id, p.id from profile_grant g join profile p on p.id = g.profile_id \
         join household h on h.id = p.household_id where h.name = $1 and p.slug = 'alex' and g.role = 'owner'",
    )
    .bind(DEMO_HOUSEHOLD)
    .fetch_one(env.pool())
    .await?;
    let mut alex = env.as_user(owner).await?;
    let pid = profile.to_string();

    // everything the IPS reads, by default
    let (made, pl) = share(&mut alex, &pid, json!({"lang": "en", "label": "Analítica LabNorte"})).await?;
    let all = ["read:labs", "read:records", "read:summary"];
    assert_eq!(made["link"]["categories"], json!(all));
    let plain = open(&env, &pl, None).await?;
    assert_eq!(plain, ips(&env, profile, &all).await?);
    let bundle: Value = serde_json::from_slice(&plain)?;
    assert_eq!(bundle["resourceType"], "Bundle");
    assert!(bundle.to_string().contains("30954-2"), "the Results section is there");

    // records only: the labs stay home
    let (_, pl) = share(&mut alex, &pid, json!({"lang": "en", "categories": ["read:records"]})).await?;
    let only = ["read:records", "read:summary"];
    assert_eq!(open(&env, &pl, None).await?, ips(&env, profile, &only).await?);
    assert_ne!(
        ips(&env, profile, &only).await?,
        ips(&env, profile, &all).await?,
        "a control that can fail"
    );

    // a lock binds the owner's own links: labs locked, the default leaves them out, asking is refused
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, profile, &scope_set(["read:labs"])).await?;
    let (made, pl) = share(&mut alex, &pid, json!({"lang": "en"})).await?;
    assert_eq!(made["link"]["categories"], json!(only));
    assert_eq!(open(&env, &pl, None).await?, ips(&env, profile, &only).await?);
    let r = alex
        .post(
            &format!("/api/profiles/{pid}/shl"),
            &json!({"categories": ["read:labs"]}),
        )
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "category_closed"),
        "{:?}",
        r.json
    );

    // sensitive and genome categories are never a link's
    for c in [
        "read:sensitive",
        "read:genome",
        "read:genome_raw",
        "read:documents_text",
    ] {
        let r = alex
            .post(&format!("/api/profiles/{pid}/shl"), &json!({"categories": [c]}))
            .await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{c}: {:?}", r.json);
    }
    let cats: Vec<Vec<String>> = sqlx::query_scalar("select categories from shl")
        .fetch_all(env.pool())
        .await?;
    assert!(cats.iter().flatten().all(|c| all.contains(&c.as_str())), "{cats:?}");
    Ok(())
}

/// The manifest and file shapes of the spec, as an outside client reads them.
#[tokio::test]
async fn the_link_manifest_and_file_follow_the_shl_spec() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({"label": "Para la consulta", "days": 3})).await?;
    // payload: url of at most 128 characters on the share host, a 43-character key, exp, label
    let url = pl["url"].as_str().unwrap_or_default();
    assert!(
        url.starts_with(&format!("{SHARE}/api/shl/")) && url.len() <= 128,
        "{url}"
    );
    assert_eq!(pl["key"].as_str().map(str::len), Some(43));
    assert!(pl.get("flag").is_none(), "no passcode, no P");
    assert_eq!(pl["label"], "Para la consulta");
    let exp = pl["exp"].as_i64().unwrap_or_default();
    let in3 = (chrono::Utc::now() + chrono::Duration::days(3)).timestamp();
    assert!((in3 - exp).abs() < 60, "{exp} {in3}");
    assert_eq!(made["link"]["passcode"], false);
    // preflight for a viewer on another origin
    let r = env
        .anon()
        .send(
            Method::OPTIONS,
            &path_of(url),
            None,
            &[
                ("origin", "https://viewer.example"),
                ("access-control-request-method", "POST"),
            ],
        )
        .await?;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.header("access-control-allow-origin"), "*");
    assert!(r.header("access-control-allow-methods").contains("POST"));
    // manifest
    let m = manifest(&env, &pl, None).await?;
    assert_eq!(m.status, StatusCode::OK);
    assert_eq!(m.header("content-type"), "application/json");
    assert_eq!(m.header("access-control-allow-origin"), "*");
    assert_eq!(m.json["status"], "finalized");
    assert_eq!(m.json["files"].as_array().map(Vec::len), Some(1));
    // the bare type: shc-web-reader, IPSviewer and kill-the-clipboard compare the whole string, and
    // "files array" lets the fhirVersion parameter out (a client then assumes 4.0.1, which it is)
    assert_eq!(m.json["files"][0]["contentType"], FHIR_JSON);
    assert!(
        m.json["files"][0]["location"]
            .as_str()
            .unwrap_or_default()
            .starts_with(SHARE)
    );
    // a recipient is required (1..1)
    let r = env
        .anon()
        .send(Method::POST, &path_of(url), Some(&json!({"recipient": "  "})), &[])
        .await?;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // no U flag: a GET of the manifest URL is not a way in, and a HEAD of the file writes nothing
    assert_eq!(
        env.anon().get(&path_of(url)).await?.status,
        StatusCode::METHOD_NOT_ALLOWED
    );
    let before = env.scalar_i64("select count(*) from shl_access").await?;
    let r = env.anon().send(Method::HEAD, &location(&m), None, &[]).await?;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(env.scalar_i64("select count(*) from shl_access").await?, before);
    // ".files.location links": the lifetime SHALL NOT exceed one hour (the spec's number, not ours),
    // measured from the moment the ticket was issued: inside the window around a fresh manifest
    let issued_from = Utc::now();
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::OK);
    let issued_to = Utc::now();
    let until: DateTime<Utc> = sqlx::query_scalar(
        "select ticket_expires_at from shl_access where ticket_expires_at is not null order by id desc limit 1",
    )
    .fetch_one(env.pool())
    .await?;
    let hour = chrono::Duration::seconds(3600);
    assert!(
        until >= issued_from + hour && until <= issued_to + hour,
        "{issued_from} .. {issued_to} -> {until}"
    );
    let f = env.anon().get(&location(&m)).await?;
    assert_eq!(f.status, StatusCode::OK);
    assert_eq!(f.header("access-control-allow-origin"), "*");
    Ok(())
}

#[tokio::test]
async fn revoke_and_expiry_answer_404_and_revoke_deletes_the_file() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({})).await?;
    let m = manifest(&env, &pl, None).await?;
    let loc = location(&m);
    assert_eq!(env.anon().get(&loc).await?.status, StatusCode::OK);
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let r = alex.delete(&format!("/api/profiles/alex/shl/{id}")).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(env.anon().get(&loc).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(env.scalar_i64("select count(*) from shl_file").await?, 0);
    // a second revoke (a double click) answers the same and changes nothing
    let audited = env
        .scalar_i64("select count(*) from audit_event where action = 'shl.revoke'")
        .await?;
    let r = alex.delete(&format!("/api/profiles/alex/shl/{id}")).await?;
    assert_eq!(
        (r.status, r.json["revoked"].clone()),
        (StatusCode::OK, json!(true)),
        "{:?}",
        r.json
    );
    assert_eq!(
        env.scalar_i64("select count(*) from audit_event where action = 'shl.revoke'")
            .await?,
        audited
    );
    let listed = alex.get("/api/profiles/alex/shl").await?;
    assert_eq!(
        (&listed.json["items"][0]["state"], &listed.json["items"][0]["reason"]),
        (&json!("revoked"), &json!("person")),
        "{:?}",
        listed.json
    );

    // expiry: the link, and a location it gave out before
    let (made, pl) = share(&mut alex, "alex", json!({})).await?;
    let m = manifest(&env, &pl, None).await?;
    sqlx::query("update shl set expires_at = now() - interval '1 second' where id = $1::uuid")
        .bind(made["link"]["id"].as_str().unwrap_or_default())
        .execute(env.pool())
        .await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::NOT_FOUND);

    // a location past its hour, on a live link
    let (_, pl) = share(&mut alex, "alex", json!({})).await?;
    let m = manifest(&env, &pl, None).await?;
    sqlx::query(
        "update shl_access set ticket_expires_at = now() - interval '1 second' where ticket_sha256 is not null",
    )
    .execute(env.pool())
    .await?;
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        manifest(&env, &pl, None).await?.status,
        StatusCode::OK,
        "a new manifest gives a new one"
    );
    Ok(())
}

/// The key lives only in the link: no table holds it, the manifest id, a location ticket or the
/// passcode, and the one file the server keeps is ciphertext that another key does not open.
#[tokio::test]
async fn no_plaintext_and_no_key_is_stored_on_the_server() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let m = manifest(&env, &pl, Some(PIN)).await?;
    let loc = location(&m);
    let key = key_of(&pl)?;
    let id = pl["url"]
        .as_str()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let ticket = loc.rsplit('/').next().unwrap_or_default().to_string();
    let hex = |b: &[u8]| -> String { b.iter().map(|b| format!("{b:02x}")).collect() };
    let key_hex = hex(&key);
    // a bytea column prints as hex: the id or the ticket stored as raw bytes would show only so
    let (id_hex, ticket_hex) = (hex(id.as_bytes()), hex(ticket.as_bytes()));
    let tables: Vec<String> = sqlx::query_scalar(
        "select table_name::text from information_schema.tables where table_schema = current_schema() \
         and table_type = 'BASE TABLE' order by 1",
    )
    .fetch_all(env.pool())
    .await?;
    for t in &tables {
        let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select coalesce(string_agg(t::text, E'\\n'), '') from \"{t}\" t"
        )))
        .fetch_one(env.pool())
        .await?;
        for (what, needle) in [
            ("key", pl["key"].as_str().unwrap_or("?")),
            ("key hex", &key_hex),
            ("manifest id", &id),
            ("manifest id hex", &id_hex),
            ("ticket", &ticket),
            ("ticket hex", &ticket_hex),
            ("passcode", PIN),
        ] {
            assert!(!text.contains(needle), "the {what} is in table {t}");
        }
    }
    // the stored file: ciphertext that opens with the link's key only
    let jwe: String = sqlx::query_scalar("select jwe from shl_file")
        .fetch_one(env.pool())
        .await?;
    let opened = jose::decrypt(&key, &jwe, 1 << 24).map_err(|e| anyhow::anyhow!("{e}"))?;
    let other = [7u8; jose::KEY_LEN];
    assert!(jose::decrypt(&other, &jwe, 1 << 24).is_err());
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(jwe.split('.').next().unwrap_or_default())?)?;
    assert_eq!(
        (header["alg"].as_str(), header["enc"].as_str()),
        (Some("dir"), Some("A256GCM"))
    );
    assert_eq!(jwe.split('.').nth(1), Some(""), "dir: no encrypted key part");
    let plain = String::from_utf8(opened.plaintext)?;
    assert!(plain.contains("\"resourceType\": \"Bundle\""));
    assert!(!jwe.contains("Bundle"));
    Ok(())
}

/// Sharing is a person's act in the browser: an access token gets 403 on every share route.
#[tokio::test]
async fn a_bearer_token_gets_403_on_every_share_route() -> R {
    let env = env().await?;
    let mut c = env.pool().acquire().await?;
    let t = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: env.user("alex"),
            label: "agent",
            profile_ids: vec![env.profile("alex")],
            scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    let bearer = format!("Bearer {}", t.plaintext);
    let id = Uuid::new_v4();
    for (m, p, body) in [
        (Method::GET, "/api/profiles/alex/shl".to_string(), None),
        (Method::POST, "/api/profiles/alex/shl".to_string(), Some(json!({}))),
        (Method::GET, format!("/api/profiles/alex/shl/{id}/access"), None),
        (Method::DELETE, format!("/api/profiles/alex/shl/{id}"), None),
    ] {
        let r = env
            .anon()
            .send(m.clone(), &p, body.as_ref(), &[("authorization", bearer.as_str())])
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::FORBIDDEN, "forbidden"),
            "{m} {p}: {:?}",
            r.json
        );
    }
    assert_eq!(env.scalar_i64("select count(*) from shl").await?, 0);
    Ok(())
}

/// Alex is Sam's viewer and Carmen's caregiver; Sam is Lucía's guardian, here through break-glass.
/// Each is refused; Alex as owner and as Lucía's guardian shares.
#[tokio::test]
async fn a_viewer_a_caregiver_and_a_break_glass_contact_are_each_refused() -> R {
    let env = env().await?;
    sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    for (who, p) in [("alex", "sam"), ("alex", "carmen"), ("sam", "lucia")] {
        let mut c = env.as_user(env.user(who)).await?;
        for (m, body) in [(Method::POST, Some(json!({}))), (Method::GET, None)] {
            let r = c
                .send(m.clone(), &format!("/api/profiles/{p}/shl"), body.as_ref(), &[])
                .await?;
            assert_eq!(
                (r.status, r.code()),
                (StatusCode::FORBIDDEN, "not_sharer"),
                "{m} {p}: {:?}",
                r.json
            );
            assert!(!r.json.to_string().contains("read:"), "no scope name: {:?}", r.json);
        }
    }
    assert_eq!(env.scalar_i64("select count(*) from shl").await?, 0);
    // /me says which grant is break-glass, so the page offers no form and no menu item it refuses
    let mut sam = env.as_user(env.user("sam")).await?;
    for path in ["/api/me", "/api/profiles"] {
        let r = sam.get(path).await?;
        let list = if path == "/api/me" {
            &r.json["profiles"]
        } else {
            &r.json
        };
        let bg: Vec<(String, bool)> = list
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                (
                    p["slug"].as_str().unwrap_or_default().to_string(),
                    p["break_glass"] == true,
                )
            })
            .collect();
        assert!(bg.contains(&("lucia".into(), true)), "{path}: {bg:?}");
        assert!(bg.iter().all(|(s, b)| *b == (s == "lucia")), "{path}: {bg:?}");
        assert!(
            list.as_array()
                .into_iter()
                .flatten()
                .all(|p| p["break_glass"].is_boolean()),
            "{path}"
        );
    }
    let mut alex = env.as_user(env.user("alex")).await?;
    share(&mut alex, "alex", json!({})).await?;
    share(&mut alex, "lucia", json!({})).await?;
    // a link stops when its creator may no longer share: Alex's guardianship of Lucía ends
    let (_, pl) = share(&mut alex, "lucia", json!({})).await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::OK);
    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(env.user("alex"))
        .bind(env.profile("lucia"))
        .execute(env.pool())
        .await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn creating_a_link_needs_a_fresh_step_up_and_a_share_address() -> R {
    let mut env = env().await?;
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale.post("/api/profiles/alex/shl", &json!({})).await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));
    for bad in [
        json!({"days": 0}),
        json!({"days": 366}),
        json!({"passcode": "123"}),
        json!({"lang": "xx"}),
        json!({"label": "x".repeat(81)}),
    ] {
        let mut alex = env.as_user(env.user("alex")).await?;
        let r = alex.post("/api/profiles/alex/shl", &bad).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(
            !r.json.to_string().contains("123"),
            "a passcode is never echoed: {}",
            r.json
        );
    }
    env.settings.share_url = None;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex.post("/api/profiles/alex/shl", &json!({})).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "sharing_off"));
    assert_eq!(env.scalar_i64("select count(*) from shl").await?, 0);
    Ok(())
}

/// The page learns that sharing is off from `GET /api/me` before anyone fills the form, with the
/// setting that turns it on, and the same answer turns on with `OWNHEALTH_SHARE_URL`.
#[tokio::test]
async fn me_says_sharing_is_off_before_any_form() -> R {
    let mut env = env().await?;
    env.settings.share_url = None;
    let mut alex = env.as_user(env.user("alex")).await?;
    let me = alex.get("/api/me").await?;
    assert_eq!(me.status, StatusCode::OK, "{:?}", me.json);
    assert_eq!(
        me.json["features"]["sharing"],
        json!({"on": false, "settings": ["OWNHEALTH_SHARE_URL"]})
    );
    // the route refuses by the same rule the page reads
    let r = alex.post("/api/profiles/alex/shl", &json!({})).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "sharing_off"));
    env.settings.share_url = Some(SHARE.into());
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(
        alex.get("/api/me").await?.json["features"]["sharing"]["on"],
        json!(true)
    );
    Ok(())
}

/// The access log the owner reads, and the audit rows: one per answer, actor share. The recipient's
/// words stay in the access log; the audit log keeps only their hash.
#[tokio::test]
async fn each_answer_writes_one_access_row_and_one_audit_row() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    manifest(&env, &pl, Some(WRONG)).await?;
    let m = manifest(&env, &pl, Some(PIN)).await?;
    env.anon().get(&location(&m)).await?;
    let r = alex.get(&format!("/api/profiles/alex/shl/{id}/access")).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let kinds: Vec<&str> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["kind"].as_str())
        .collect();
    assert_eq!(kinds, ["file", "manifest", "passcode_wrong"]);
    assert_eq!(r.json["items"][0]["recipient"], "Dr. Carmen Ortega, LabNorte");
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "select actor_kind, via, action, args_summary from audit_event where tool = 'shl' and actor_kind = 'share' order by id",
    )
    .fetch_all(env.pool())
    .await?;
    let actions: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
    assert_eq!(actions, ["shl.passcode_wrong", "shl.manifest", "shl.file"]);
    for (kind, via, _, args) in &rows {
        assert_eq!((kind.as_str(), via.as_str()), ("share", "share"));
        assert!(!args.as_deref().unwrap_or_default().contains("Ortega"), "{args:?}");
    }
    let listed = alex.get("/api/profiles/alex/shl").await?;
    assert_eq!(listed.json["items"][0]["opened"], 1);
    assert_eq!(listed.json["items"][0]["attempts_left"], ATTEMPTS - 1);
    // the creation is audited with the facts that can leave
    let created = env
        .scalar_i64("select count(*) from audit_event where action = 'shl.create' and actor_kind = 'user'")
        .await?;
    assert_eq!(created, 1);
    Ok(())
}

/// "Polling Manifest for Changes": too many requests get 429 with Retry-After.
#[tokio::test]
async fn a_link_answers_a_limited_number_of_times_an_hour() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({})).await?;
    sqlx::query(
        "insert into shl_access (shl_id, kind, recipient) select id, 'manifest', 'synthetic' from shl, \
         generate_series(1, $1)",
    )
    .bind(RATE_PER_HOUR)
    .execute(env.pool())
    .await?;
    let r = manifest(&env, &pl, None).await?;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.header("access-control-allow-origin"), "*");
    // the hour filled just now: room again in about an hour
    let wait: i64 = r.header("retry-after").parse()?;
    assert!((3590..=3600).contains(&wait), "{wait}");
    // the same answers 601 s old: room again 2999 s from now, not after a fixed 600 s
    sqlx::query("update shl_access set at = at - interval '601 seconds'")
        .execute(env.pool())
        .await?;
    let r = manifest(&env, &pl, None).await?;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let wait: i64 = r.header("retry-after").parse()?;
    assert!((2990..=2999).contains(&wait), "{wait}");
    // one answer older than the hour makes room
    sqlx::query("update shl_access set at = now() - interval '61 minutes' where id = (select min(id) from shl_access)")
        .execute(env.pool())
        .await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::OK);
    Ok(())
}

/// A manifest request from `peer`, with an X-Forwarded-For header when given: the TCP peer the
/// server sees is the proxy in front of it, or the client itself.
async fn manifest_from(env: &Env, pl: &Value, peer: &str, xff: Option<&str>) -> anyhow::Result<StatusCode> {
    let body = json!({"recipient": "Dr. Carmen Ortega, LabNorte"});
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(path_of(pl["url"].as_str().unwrap_or_default()))
        .header("host", "testserver")
        .header("content-type", "application/json");
    if let Some(x) = xff {
        req = req.header("x-forwarded-for", x);
    }
    let mut req = req.body(Body::from(serde_json::to_vec(&body)?))?;
    req.extensions_mut()
        .insert(ConnectInfo(peer.parse::<std::net::SocketAddr>()?));
    Ok(env.anon().app.oneshot(req).await?.status())
}

/// The access log names the client, never the proxy hop: X-Forwarded-For counts only when the
/// direct peer is a trusted proxy (OWNHEALTH_TRUSTED_PROXIES), and what the client wrote into the
/// header itself stays left of the address the proxy saw. Documentation addresses (RFC 5737).
#[tokio::test]
async fn the_access_log_keeps_the_client_address_and_trusts_only_a_trusted_proxy() -> R {
    let mut env = env().await?;
    env.settings.trusted_proxies = vec!["172.16.0.0/12".parse()?];
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    // Caddy (172.18.0.3) forwards for the tunnel hop (172.18.0.1), which forwards for the client
    let chain = "198.51.100.66, 203.0.113.9, 172.18.0.1";
    assert_eq!(
        manifest_from(&env, &pl, "172.18.0.3:40000", Some(chain)).await?,
        StatusCode::OK
    );
    // a peer that is no proxy: its own address, whatever header it sends
    assert_eq!(
        manifest_from(&env, &pl, "198.51.100.20:40000", Some("203.0.113.77")).await?,
        StatusCode::OK
    );
    let r = alex.get(&format!("/api/profiles/alex/shl/{id}/access")).await?;
    let ips: Vec<&str> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["ip"].as_str())
        .collect();
    assert_eq!(ips, ["198.51.100.20", "203.0.113.9"], "{:?}", r.json);
    let audited: Vec<Option<String>> =
        sqlx::query_scalar("select host(ip) from audit_event where actor_kind = 'share' order by id")
            .fetch_all(env.pool())
            .await?;
    assert_eq!(audited, [Some("203.0.113.9".into()), Some("198.51.100.20".into())]);
    // no trusted proxy configured: the peer, header or not
    env.settings.trusted_proxies.clear();
    assert_eq!(
        manifest_from(&env, &pl, "172.18.0.3:40000", Some(chain)).await?,
        StatusCode::OK
    );
    let last: Option<String> = sqlx::query_scalar("select host(ip) from shl_access order by id desc limit 1")
        .fetch_one(env.pool())
        .await?;
    assert_eq!(last.as_deref(), Some("172.18.0.3"));
    Ok(())
}

/// A lock set, or the creator's grant narrowed, after the link was made stops that link at once:
/// the manifest and a file location handed out before both answer 404 (the rule "a lock means
/// never out of the house" holds for links already out, not only new ones).
#[tokio::test]
async fn a_lock_or_a_narrower_grant_stops_a_link_already_out() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    // the owner's own lock
    let (made, pl) = share(&mut alex, "alex", json!({"categories": ["read:labs"]})).await?;
    assert_eq!(made["link"]["categories"], json!(["read:labs", "read:summary"]));
    let m = manifest(&env, &pl, None).await?;
    assert_eq!(m.status, StatusCode::OK);
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::NOT_FOUND);
    // a link without the locked category keeps working: the lock stops only what it closes
    set_locks(&mut c, env.profile("alex"), &scope_set(Vec::<&str>::new())).await?;
    let (_, records) = share(&mut alex, "alex", json!({"categories": ["read:records"]})).await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    assert_eq!(manifest(&env, &records, None).await?.status, StatusCode::OK);

    // a guardian whose categories on Lucía shrink
    let (_, pl) = share(&mut alex, "lucia", json!({"categories": ["read:labs"]})).await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::OK);
    sqlx::query(
        "update profile_grant set categories = array['read:summary', 'read:records'] \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("alex"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    Ok(())
}

/// The creator's login disabled, the creator's grant expired, or the grant turned into break-glass:
/// the link stops.
#[tokio::test]
async fn a_disabled_creator_or_an_expired_grant_stops_the_link() -> R {
    let env = env().await?;
    // Sam is Lucía's guardian; the same grant becomes break-glass
    let mut sam = env.as_user(env.user("sam")).await?;
    let (_, by_sam) = share(&mut sam, "lucia", json!({})).await?;
    assert_eq!(manifest(&env, &by_sam, None).await?.status, StatusCode::OK);
    sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    assert_eq!(manifest(&env, &by_sam, None).await?.status, StatusCode::NOT_FOUND);
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "lucia", json!({})).await?;
    let (_, own) = share(&mut alex, "alex", json!({})).await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::OK);
    sqlx::query(
        "update profile_grant set expires_at = now() - interval '1 second' where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("alex"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(manifest(&env, &own, None).await?.status, StatusCode::OK);
    sqlx::query("update app_user set disabled_at = now() where id = $1")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    assert_eq!(manifest(&env, &own, None).await?.status, StatusCode::NOT_FOUND);
    Ok(())
}

/// A location ticket opens the file of its own link only: a ticket from link A on link B's path is
/// 404, so a ticket never skips B's passcode.
#[tokio::test]
async fn a_ticket_opens_only_its_own_link() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, a) = share(&mut alex, "alex", json!({})).await?;
    let (_, b) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let ticket_a = location(&manifest(&env, &a, None).await?)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let b_path = path_of(b["url"].as_str().unwrap_or_default());
    let r = env.anon().get(&format!("{b_path}/file/{ticket_a}")).await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // the control: the same ticket on its own link opens
    let a_path = path_of(a["url"].as_str().unwrap_or_default());
    assert_eq!(
        env.anon().get(&format!("{a_path}/file/{ticket_a}")).await?.status,
        StatusCode::OK
    );
    // every link has its own random key, and never a constant one
    assert_ne!(key_of(&a)?, key_of(&b)?);
    assert_ne!(key_of(&a)?, [0u8; jose::KEY_LEN]);
    // a location never outlives its link: one 10 minutes from its end gets a 10-minute location
    sqlx::query("update shl set expires_at = now() + interval '10 minutes'")
        .execute(env.pool())
        .await?;
    assert_eq!(manifest(&env, &a, None).await?.status, StatusCode::OK);
    let ok = env
        .scalar_i64(
            "select count(*) from shl_access a join shl s on s.id = a.shl_id \
             where a.id = (select max(id) from shl_access where ticket_sha256 is not null) \
             and a.ticket_expires_at <= s.expires_at",
        )
        .await?;
    assert_eq!(ok, 1);
    Ok(())
}

/// Sharing turned off (OWNHEALTH_SHARE_URL unset) stops what was handed out before: a file location
/// is 404 too, and a manifest request is 404 before its body is read.
#[tokio::test]
async fn turning_sharing_off_stops_locations_already_handed_out() -> R {
    let mut env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({})).await?;
    let m = manifest(&env, &pl, None).await?;
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::OK);
    env.settings.share_url = None;
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::NOT_FOUND);
    let path = path_of(pl["url"].as_str().unwrap_or_default());
    let r = env.anon().send(Method::POST, &path, Some(&json!({})), &[]).await?;
    assert_eq!((r.status, r.code()), (StatusCode::NOT_FOUND, "unknown"), "{:?}", r.json);
    // with sharing on, an unknown link is 404 whatever the body
    env.settings.share_url = Some(SHARE.into());
    let r = env
        .anon()
        .send(
            Method::POST,
            &format!("/api/shl/{}", "A".repeat(43)),
            Some(&json!({})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    Ok(())
}

/// A request with no passcode on a link that needs one costs no attempt, but the owner sees it in
/// the access log and it counts toward the hourly limit.
#[tokio::test]
async fn a_request_without_the_passcode_is_logged_and_limited() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    for _ in 0..RATE_PER_HOUR {
        let r = manifest(&env, &pl, None).await?;
        assert_eq!(r.json, json!({"remainingAttempts": ATTEMPTS}));
    }
    let r = manifest(&env, &pl, None).await?;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    let r = alex.get(&format!("/api/profiles/alex/shl/{id}/access")).await?;
    let kinds: BTreeSet<&str> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["kind"].as_str())
        .collect();
    assert_eq!(kinds, BTreeSet::from(["passcode_missing"]));
    assert_eq!(r.json["items"].as_array().map(Vec::len), Some(RATE_PER_HOUR as usize));
    let denied = env
        .scalar_i64("select count(*) from audit_event where action = 'shl.passcode_missing' and result_kind = 'denied'")
        .await?;
    assert_eq!(denied, RATE_PER_HOUR);
    Ok(())
}

/// A link out of passcode attempts is dead: a location it gave out before is 404, and its file is
/// deleted at once. The file of an expired link goes with the scheduler's next pass.
#[tokio::test]
async fn a_locked_out_or_expired_link_loses_its_file() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({"passcode": PIN})).await?;
    let locked = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let m = manifest(&env, &pl, Some(PIN)).await?;
    for _ in 0..ATTEMPTS {
        manifest(&env, &pl, Some(WRONG)).await?;
    }
    assert_eq!(env.anon().get(&location(&m)).await?.status, StatusCode::NOT_FOUND);
    let files = |id: String| {
        let pool = env.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>("select count(*) from shl_file where shl_id = $1::uuid")
                .bind(id)
                .fetch_one(&pool)
                .await
        }
    };
    assert_eq!(files(locked.clone()).await?, 0, "locked out: the file is gone");

    let (made, _) = share(&mut alex, "alex", json!({})).await?;
    let expired = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let (made, _) = share(&mut alex, "alex", json!({})).await?;
    let live = made["link"]["id"].as_str().unwrap_or_default().to_string();
    sqlx::query("update shl set expires_at = now() - interval '1 second' where id = $1::uuid")
        .bind(&expired)
        .execute(env.pool())
        .await?;
    // the scheduler's own pass, not the sweep called by hand: unhooking the sweep from the
    // scheduler leaves the file, and fails here
    assert_eq!(
        files(expired.clone()).await?,
        1,
        "a control that can fail: the file is still there"
    );
    ownhealth_core::sources::scheduler_tick(&job_ctx(&env)).await?;
    assert_eq!(files(expired).await?, 0, "expired: the scheduler's sweep deleted it");
    assert_eq!(files(live).await?, 1, "a live link keeps its file");
    Ok(())
}

/// The recipient has no account: a section the person did not share says it is not in this link,
/// never "this account cannot read them", and every link's Composition carries the same one
/// sentence about what a link holds, in the link's language.
#[tokio::test]
async fn the_recipient_reads_not_shared_and_the_same_notice_on_every_link() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    for (lang, not_in, notice, account) in [
        (
            "en",
            "Not included in this link.",
            "This summary holds only what the person chose to share, and never a sensitive category.",
            "this account",
        ),
        (
            "es",
            "No se incluye en este enlace.",
            "Este resumen contiene solo lo que la persona eligió compartir, y nunca una categoría sensible.",
            "esta cuenta",
        ),
    ] {
        for cats in [json!(["read:labs"]), json!(["read:labs", "read:records"])] {
            let (_, pl) = share(&mut alex, "alex", json!({"lang": lang, "categories": cats})).await?;
            let bundle: Value = serde_json::from_slice(&open(&env, &pl, None).await?)?;
            let comp = &bundle["entry"][0]["resource"];
            let narratives: Vec<String> = comp["section"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| s["text"]["div"].as_str().unwrap_or_default().to_string())
                .collect();
            assert!(
                narratives.iter().all(|d| !d.contains(account)),
                "{lang} {cats}: {narratives:?}"
            );
            let withheld = narratives.iter().filter(|d| d.contains(not_in)).count();
            assert_eq!(withheld > 0, cats.as_array().map(Vec::len) == Some(1), "{lang} {cats}");
            let shown = comp["text"]["div"].as_str().unwrap_or_default();
            assert!(shown.contains(notice), "{lang} {cats}: {shown}");
        }
    }
    Ok(())
}

/// The person creating a link sees how many sensitive items it leaves out; the recipient's file
/// never names them and reads the same either way.
#[tokio::test]
async fn the_creator_sees_how_many_sensitive_items_stay_home() -> R {
    ownhealth_ops::register();
    ownhealth_ingest_structured::register();
    let env = env().await?;
    assert!(seed_demo(env.pool(), &env.settings, &env.rt.blobs, false).await?);
    let (owner, profile): (Uuid, Uuid) = sqlx::query_as(
        "select g.user_id, p.id from profile_grant g join profile p on p.id = g.profile_id \
         join household h on h.id = p.household_id where h.name = $1 and p.slug = 'alex' and g.role = 'owner'",
    )
    .bind(DEMO_HOUSEHOLD)
    .fetch_one(env.pool())
    .await?;
    let mut alex = env.as_user(owner).await?;
    let pid = profile.to_string();
    let count = |made: &Value| made["left_out"]["sensitive"].as_i64().unwrap_or(-1);
    let labs = json!({"lang": "en", "categories": ["read:labs"]});
    let (made, pl) = share(&mut alex, &pid, json!({"lang": "en"})).await?;
    let all0 = count(&made);
    let labs0 = count(&share(&mut alex, &pid, labs.clone()).await?.0);
    assert!(all0 >= 0 && labs0 >= 0, "{made:?}");
    let before: Value = serde_json::from_slice(&open(&env, &pl, None).await?)?;
    // two new synthetic conditions, added as a person adds them: a plain twin and one tagged mental health
    condition(&env, profile, "SYNTH-PLAIN-50", &[]).await?;
    condition(&env, profile, "SYNTH-SENSITIVE-50", &["mental_health"]).await?;
    let (made, pl) = share(&mut alex, &pid, json!({"lang": "en"})).await?;
    assert_eq!(count(&made), all0 + 1, "{made:?}");
    let after = String::from_utf8(open(&env, &pl, None).await?)?;
    assert!(
        after.contains("SYNTH-PLAIN-50"),
        "a control that can fail: the plain twin is in the link"
    );
    assert!(
        !after.contains("SYNTH-SENSITIVE-50"),
        "the sensitive one left the house"
    );
    let after: Value = serde_json::from_str(&after)?;
    assert_eq!(
        after["entry"][0]["resource"]["text"], before["entry"][0]["resource"]["text"],
        "the notice is the same with or without anything left out"
    );
    // labs only: the condition is in no section the link carries
    assert_eq!(count(&share(&mut alex, &pid, labs).await?.0), labs0);
    Ok(())
}

/// The refusals a person can meet each have their own code, and none shows an internal scope name.
#[tokio::test]
async fn a_closed_category_and_a_locked_summary_have_their_own_code() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"categories": ["read:labs"]}))
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "category_closed"),
        "{:?}",
        r.json
    );
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:summary"])).await?;
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"categories": ["read:labs"]}))
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "summary_closed"),
        "{:?}",
        r.json
    );
    assert!(!r.json.to_string().contains("read:"), "no scope name: {:?}", r.json);
    assert!(r.json.to_string().contains("summary is locked"), "{:?}", r.json);
    // the owner still lists and revokes with the summary locked
    assert_eq!(alex.get("/api/profiles/alex/shl").await?.status, StatusCode::OK);
    // a guardian whose grant leaves the summary out meets the same code, with the cause that is true
    let lucia = env.profile("lucia");
    let narrowed = scope_set(["read:labs", "read:records"]);
    set_grant(&mut c, env.user("alex"), lucia, "guardian", Some(&narrowed), None, None).await?;
    let r = alex.post("/api/profiles/lucia/shl", &json!({})).await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "summary_closed"),
        "{:?}",
        r.json
    );
    assert!(!r.json.to_string().contains("locked"), "no lock on Lucía: {:?}", r.json);
    assert!(r.json.to_string().contains("access to this profile"), "{:?}", r.json);
    Ok(())
}

/// The list names what a new link of this person may carry on the profile (`open`, what create
/// accepts), so the page offers nothing the create refuses: the owner's own lock and a narrower
/// grant each take a category away, and without the summary nothing can be shared.
#[tokio::test]
async fn the_list_names_the_categories_a_new_link_may_carry() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let all = json!(["read:labs", "read:records", "read:summary"]);
    assert_eq!(alex.get("/api/profiles/alex/shl").await?.json["open"], all);
    assert_eq!(alex.get("/api/profiles/lucia/shl").await?.json["open"], all);
    // the owner's own lock
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    let open = alex.get("/api/profiles/alex/shl").await?.json["open"].clone();
    assert_eq!(open, json!(["read:records", "read:summary"]));
    // what the list names is accepted, what it leaves out is refused
    share(&mut alex, "alex", json!({"categories": open})).await?;
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"categories": ["read:labs"]}))
        .await?;
    assert_eq!(r.code(), "category_closed", "{:?}", r.json);
    // a guardian whose grant leaves the summary out: nothing can be shared
    let narrowed = scope_set(["read:labs", "read:records"]);
    set_grant(
        &mut c,
        env.user("alex"),
        env.profile("lucia"),
        "guardian",
        Some(&narrowed),
        None,
        None,
    )
    .await?;
    let open = alex.get("/api/profiles/lucia/shl").await?.json["open"].clone();
    assert_eq!(open, json!(["read:labs", "read:records"]));
    let r = alex
        .post("/api/profiles/lucia/shl", &json!({"categories": open}))
        .await?;
    assert_eq!(r.code(), "summary_closed", "{:?}", r.json);
    // a lock on the summary does the same for the owner
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:summary"])).await?;
    assert_eq!(
        alex.get("/api/profiles/alex/shl").await?.json["open"],
        json!(["read:labs", "read:records"])
    );
    Ok(())
}

/// Reading the link list and a link's access log (recipients, addresses) writes one audit row each,
/// as every read of the profile does.
#[tokio::test]
async fn reading_the_links_and_their_access_log_is_audited() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, _) = share(&mut alex, "alex", json!({})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(alex.get("/api/profiles/alex/shl").await?.status, StatusCode::OK);
    let r = alex.get(&format!("/api/profiles/alex/shl/{id}/access")).await?;
    assert_eq!(r.status, StatusCode::OK);
    let rows: Vec<(String, String, Option<Vec<String>>)> = sqlx::query_as(
        "select actor_kind, action, resource_ids from audit_event where action in ('shl.list', 'shl.access') order by id",
    )
    .fetch_all(env.pool())
    .await?;
    assert_eq!(
        rows,
        [
            ("user".to_string(), "shl.list".to_string(), None),
            ("user".to_string(), "shl.access".to_string(), Some(vec![id]))
        ]
    );
    Ok(())
}

/// The person creating a link sees how many sensitive records stay home only when they may read
/// them: a guardian whose grant lacks read:sensitive gets no count at all, not even 0, so the answer
/// says nothing about whether such records exist. The audit row never holds the count, for anyone:
/// other managers of the profile read that row too.
#[tokio::test]
async fn a_creator_without_read_sensitive_gets_no_sensitive_count() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let lucia = env.profile("lucia");
    condition(&env, lucia, "SYNTH-SENSITIVE-50-LUCIA", &["reproductive"]).await?;
    let records = json!({"categories": ["read:records"]});
    let counted = "select count(*) from audit_event where action = 'shl.create' and withheld ? 'sensitive'";
    // the control: a guardian whose grant holds read:sensitive sees the count in the answer
    let (made, _) = share(&mut alex, "lucia", records.clone()).await?;
    assert_eq!(made["left_out"], json!({"sensitive": 1}), "{made:?}");
    assert_eq!(env.scalar_i64(counted).await?, 0, "the audit row has no count");
    // the same guardian without read:sensitive
    let mut c = env.pool().acquire().await?;
    let narrowed = scope_set(["read:summary", "read:labs", "read:records"]);
    set_grant(&mut c, env.user("alex"), lucia, "guardian", Some(&narrowed), None, None).await?;
    let (made, _) = share(&mut alex, "lucia", records).await?;
    assert!(made.get("left_out").is_none(), "no count, not even 0: {made:?}");
    assert_eq!(env.scalar_i64(counted).await?, 0, "the audit row has no count either");
    Ok(())
}

/// One MCP `resources/read` with a token of `user` on `profile` that holds `scopes`.
async fn mcp_resource(env: &Env, user: Uuid, profile: Uuid, scopes: &[&str], uri: &str) -> anyhow::Result<Value> {
    use ownhealth_auth::tokens::{TokenIn, create_token};
    let mut c = env.pool().acquire().await?;
    let tok = create_token(
        &mut c,
        &TokenIn {
            user_id: user,
            label: "test token",
            profile_ids: vec![profile],
            scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
            default_profile: None,
            days: 1,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "resources/read",
        "params": {"uri": uri,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {}", tok.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "resources/read")
        .header("mcp-name", uri)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(env.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(status, StatusCode::OK, "{v}");
    let text = v
        .pointer("/result/contents/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("no resource text: {v}"))?;
    Ok(serde_json::from_str(text)?)
}

/// A second guardian of the profile, whose grant lacks read:sensitive, never learns from the
/// creator's shl.create row how many sensitive records exist: not through `/api/audit`, not through
/// the MCP access log. (Lucía's profile is unclaimed, so both her guardians manage it.)
#[tokio::test]
async fn another_manager_never_reads_the_sensitive_count_of_a_link() -> R {
    let env = env().await?;
    let lucia = env.profile("lucia");
    let narrowed = ["read:summary", "read:labs", "read:records"];
    let mut c = env.pool().acquire().await?;
    set_grant(
        &mut c,
        env.user("sam"),
        lucia,
        "guardian",
        Some(&scope_set(narrowed)),
        None,
        None,
    )
    .await?;
    condition(&env, lucia, "SYNTH-SENSITIVE-50-LUCIA", &["mental_health"]).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, _) = share(&mut alex, "lucia", json!({"categories": ["read:records"]})).await?;
    assert_eq!(
        made["left_out"],
        json!({"sensitive": 1}),
        "the creator sees it: {made:?}"
    );

    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam.get("/api/audit?profile=lucia").await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let rows: Vec<Value> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["action"] == "shl.create")
        .cloned()
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "a control that can fail: Sam reads the row: {:?}",
        r.json
    );
    assert!(rows[0]["withheld"].get("sensitive").is_none(), "{:?}", rows[0]);

    let log = mcp_resource(
        &env,
        env.user("sam"),
        lucia,
        &narrowed,
        "ownhealth://profile/lucia/access-log",
    )
    .await?;
    let rows: Vec<&Value> = log["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["action"] == "shl.create")
        .collect();
    assert_eq!(rows.len(), 1, "a control that can fail: the log has the row: {log}");
    // the stored entry holds both counts; an agent sees them only for its own calls (#625)
    assert_eq!(rows[0]["rows_out"], Value::Null, "{}", rows[0]);
    assert_eq!(rows[0]["withheld"], Value::Null, "{}", rows[0]);
    Ok(())
}

/// A body of the wrong shape answers 422 without the passcode in it: not in `input`, not in `msg`.
/// The rest of the body still comes back, so the redaction is as narrow as the secret.
#[tokio::test]
async fn a_422_on_a_link_create_never_repeats_the_passcode() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let secret = "SECRET-r63a-9137"; // ggignore: synthetic test value
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"passcode": secret, "days": "7"}))
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains(secret), "{:?}", r.json);
    assert_eq!(r.json["detail"][0]["input"]["days"], "7", "{:?}", r.json);
    // a passcode of the wrong type: serde names the value in its message
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"passcode": 91_378_642}))
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains("91378642"), "{:?}", r.json);
    // too long: the handler's own rule never echoed it, and still does not
    let long = format!("SECRET-{}", "x".repeat(70));
    let r = alex.post("/api/profiles/alex/shl", &json!({"passcode": long})).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains("SECRET-"), "{:?}", r.json);
    Ok(())
}

/// The person's list says what a recipient would meet: active, paused while sharing is off,
/// revoked (by the person, by a lock, or because the creator lost a category it carries), expired,
/// or locked out after the last wrong passcode.
#[tokio::test]
async fn the_list_shows_the_state_each_link_really_has() -> R {
    let mut env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let id = |made: &Value| made["link"]["id"].as_str().unwrap_or_default().to_string();
    let records = |label: &str| json!({"label": label, "categories": ["read:records"]});
    share(&mut alex, "alex", records("active")).await?;
    let (made, _) = share(&mut alex, "alex", records("revoked")).await?;
    alex.delete(&format!("/api/profiles/alex/shl/{}", id(&made))).await?;
    let (made, _) = share(&mut alex, "alex", records("expired")).await?;
    sqlx::query("update shl set expires_at = now() - interval '1 second' where id = $1::uuid")
        .bind(id(&made))
        .execute(env.pool())
        .await?;
    let (_, pl) = share(&mut alex, "alex", json!({"label": "locked out", "passcode": PIN})).await?;
    for _ in 0..ATTEMPTS {
        manifest(&env, &pl, Some(WRONG)).await?;
    }
    share(&mut alex, "alex", json!({"label": "lock", "categories": ["read:labs"]})).await?;
    share(
        &mut alex,
        "lucia",
        json!({"label": "narrowed", "categories": ["read:labs"]}),
    )
    .await?;
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    let narrowed = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        env.user("alex"),
        env.profile("lucia"),
        "guardian",
        Some(&narrowed),
        None,
        None,
    )
    .await?;

    let want = [
        ("active", json!("active"), Value::Null),
        ("revoked", json!("revoked"), json!("person")),
        ("expired", json!("expired"), Value::Null),
        ("locked out", json!("locked_out"), Value::Null),
        ("lock", json!("revoked"), json!("locked")),
    ];
    for (label, state, reason) in &want {
        assert_eq!(
            state_of(&mut alex, "alex", label).await?,
            (state.clone(), reason.clone()),
            "{label}"
        );
    }
    assert_eq!(
        state_of(&mut alex, "lucia", "narrowed").await?,
        (json!("revoked"), json!("access_changed"))
    );
    // the list never says active for a link that answers 404: the old field is gone
    let r = alex.get("/api/profiles/alex/shl").await?;
    assert!(r.json["items"][0].get("active").is_none(), "{:?}", r.json);

    // sharing off pauses what is live, and changes nothing else
    env.settings.share_url = None;
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(
        state_of(&mut alex, "alex", "active").await?,
        (json!("paused"), json!("sharing_off"))
    );
    assert_eq!(
        state_of(&mut alex, "alex", "revoked").await?,
        (json!("revoked"), json!("person"))
    );
    Ok(())
}

/// A lock ends a link; it does not pause it. Locking a category revokes every link that carries
/// it at that moment, and so does narrowing a creator's grant below a category a link carries.
/// Lifting the lock or widening the grant again brings back neither the link nor a file location
/// it handed out, and the file is deleted at once. A link without the category keeps working.
#[tokio::test]
async fn a_lock_or_a_narrowed_grant_ends_a_link_for_good() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut c = env.pool().acquire().await?;
    let files = |id: String| {
        let pool = env.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>("select count(*) from shl_file where shl_id = $1::uuid")
                .bind(id)
                .fetch_one(&pool)
                .await
        }
    };
    let none = scope_set(Vec::<&str>::new());

    let (made, labs) = share(&mut alex, "alex", json!({"categories": ["read:labs"]})).await?;
    let labs_id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let (_, records) = share(
        &mut alex,
        "alex",
        json!({"label": "records", "categories": ["read:records"]}),
    )
    .await?;
    let loc = location(&manifest(&env, &labs, None).await?);
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    assert_eq!(files(labs_id.clone()).await?, 0, "the lock deleted the file at once");
    set_locks(&mut c, env.profile("alex"), &none).await?;
    assert_eq!(
        manifest(&env, &labs, None).await?.status,
        StatusCode::NOT_FOUND,
        "unlocking brings nothing back"
    );
    assert_eq!(env.anon().get(&loc).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        manifest(&env, &records, None).await?.status,
        StatusCode::OK,
        "the lock ends only what it closes"
    );
    assert_eq!(
        state_of(&mut alex, "alex", "records").await?,
        (json!("active"), Value::Null)
    );

    // a guardian's grant on Lucía narrowed below labs, then widened again
    let (_, pl) = share(&mut alex, "lucia", json!({"categories": ["read:labs"]})).await?;
    let loc = location(&manifest(&env, &pl, None).await?);
    let narrowed = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        env.user("alex"),
        env.profile("lucia"),
        "guardian",
        Some(&narrowed),
        None,
        None,
    )
    .await?;
    set_grant(
        &mut c,
        env.user("alex"),
        env.profile("lucia"),
        "guardian",
        None,
        None,
        None,
    )
    .await?;
    assert_eq!(
        manifest(&env, &pl, None).await?.status,
        StatusCode::NOT_FOUND,
        "widening brings nothing back"
    );
    assert_eq!(env.anon().get(&loc).await?.status, StatusCode::NOT_FOUND);

    // a grant that runs out by itself: no write marks it, so the scheduler ends the link, and so
    // does the list when it is read before the scheduler's next pass
    let run_out = |label: &'static str| {
        let pool = env.pool().clone();
        let (user, profile) = (env.user("alex"), env.profile("lucia"));
        async move {
            sqlx::query(
                "update profile_grant set expires_at = clock_timestamp() + interval '1 second' \
                 where user_id = $1 and profile_id = $2",
            )
            .bind(user)
            .bind(profile)
            .execute(&pool)
            .await?;
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            sqlx::query_scalar::<_, Option<String>>("select revoked_reason from shl where label = $1")
                .bind(label)
                .fetch_one(&pool)
                .await
        }
    };
    let (_, pl) = share(&mut alex, "lucia", json!({"label": "runs out"})).await?;
    assert_eq!(
        run_out("runs out").await?,
        None,
        "a control that can fail: nothing marked it yet"
    );
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    ownhealth_core::sources::scheduler_tick(&job_ctx(&env)).await?;
    let reason: Option<String> = sqlx::query_scalar("select revoked_reason from shl where label = 'runs out'")
        .fetch_one(env.pool())
        .await?;
    assert_eq!(reason.as_deref(), Some("access_changed"), "the scheduler ended it");
    set_grant(
        &mut c,
        env.user("alex"),
        env.profile("lucia"),
        "guardian",
        None,
        None,
        None,
    )
    .await?;
    assert_eq!(
        manifest(&env, &pl, None).await?.status,
        StatusCode::NOT_FOUND,
        "a new grant brings nothing back"
    );
    // the list, read by Lucía's other guardian before any scheduler pass
    share(&mut alex, "lucia", json!({"label": "runs out too"})).await?;
    assert_eq!(run_out("runs out too").await?, None);
    let mut sam = env.as_user(env.user("sam")).await?;
    assert_eq!(
        state_of(&mut sam, "lucia", "runs out too").await?,
        (json!("revoked"), json!("access_changed"))
    );
    Ok(())
}

/// A deadline a few seconds ahead on the database clock, for a request to wait past behind a lock.
async fn deadline_ahead(env: &Env) -> anyhow::Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("select clock_timestamp() + interval '3 seconds'")
        .fetch_one(env.pool())
        .await?)
}

/// Returns once a request has waited behind `holder`'s lock from before `deadline` until after it, on
/// the database clock: a refusal after this comes from a deadline read after the wait, never from one
/// that had already passed when the request started. Only a long hang guard, no fixed sleep.
async fn waits_past(pool: &sqlx::PgPool, holder: i32, deadline: DateTime<Utc>) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let (waiting, ahead): (bool, bool) = sqlx::query_as(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))), clock_timestamp() < $2",
            )
            .bind(holder)
            .bind(deadline)
            .fetch_one(pool)
            .await?;
            anyhow::ensure!(ahead, "the deadline passed before the request waited behind the lock");
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        loop {
            let past: bool = sqlx::query_scalar("select clock_timestamp() > $1")
                .bind(deadline)
                .fetch_one(pool)
                .await?;
            if past {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no lock wait behind backend {holder} past the deadline in 60 s"))?
}

/// A file request that waits on the link's row lock past its ticket's hour is refused: the deadline
/// is read on the clock once the lock is held, not at the start of the request's transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_request_that_waits_past_its_ticket_hour_is_refused() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let loc = location(&manifest(&env, &pl, None).await?);
    let deadline = deadline_ahead(&env).await?;
    sqlx::query("update shl_access set ticket_expires_at = $1 where ticket_sha256 is not null")
        .bind(deadline)
        .execute(env.pool())
        .await?;
    // someone else holds the link's row (a manifest request, say) across the ticket's deadline
    let mut holder = env.pool().begin().await?;
    sqlx::query("select 1 from shl where id = $1::uuid for update")
        .bind(&id)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let mut c = env.anon();
    let waiting = tokio::spawn(async move { c.get(&loc).await });
    waits_past(env.pool(), holder_pid, deadline).await?;
    holder.commit().await?;
    let r = tokio::time::timeout(std::time::Duration::from_secs(60), waiting).await???;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    Ok(())
}

/// A manifest request that waits on the link's row lock past the link's expiry is refused. The
/// holder only locks the row, and Postgres re-checks a FOR UPDATE row's conditions after a wait only
/// when the holder changed it, so the conditions are read after the lock is taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_request_that_waits_past_the_link_expiry_is_refused() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "alex", json!({})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let deadline = deadline_ahead(&env).await?;
    sqlx::query("update shl set expires_at = $2 where id = $1::uuid")
        .bind(&id)
        .bind(deadline)
        .execute(env.pool())
        .await?;
    // someone else holds the link's row (another manifest request, say) across its expiry
    let mut holder = env.pool().begin().await?;
    sqlx::query("select 1 from shl where id = $1::uuid for update")
        .bind(&id)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let path = path_of(pl["url"].as_str().unwrap_or_default());
    let body = json!({"recipient": "Dr. Carmen Ortega, LabNorte"});
    let mut c = env.anon();
    let waiting = tokio::spawn(async move { c.send(Method::POST, &path, Some(&body), &[]).await });
    waits_past(env.pool(), holder_pid, deadline).await?;
    holder.commit().await?;
    let r = tokio::time::timeout(std::time::Duration::from_secs(60), waiting).await???;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    Ok(())
}

/// A link made while a lock on its category is being written never gets past the lock. Creation
/// holds the profile and the creator's grant, so it waits for the lock to commit, then reads the
/// lock and refuses; a lock that comes second waits for the link, and its trigger ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_made_while_a_lock_is_written_waits_for_it_and_is_refused() -> R {
    let env = env().await?;
    let mut locker = env.pool().begin().await?;
    sqlx::query("update profile set locks = array['read:labs'] where id = $1")
        .bind(env.profile("alex"))
        .execute(&mut *locker)
        .await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let making = tokio::spawn(async move {
        alex.post(
            "/api/profiles/alex/shl",
            &json!({"categories": ["read:labs"], "label": "racing"}),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    locker.commit().await?;
    let r = making.await??;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    assert_eq!(r.json["detail"]["code"], "category_closed", "{:?}", r.json);
    Ok(())
}

async fn idle_poller(
    _c: JobContext,
    _s: ownhealth_core::sources::Source,
) -> Result<ownhealth_core::sources::RunOutcome, ownhealth_core::jobs::JobError> {
    Ok(ownhealth_core::sources::RunOutcome::default())
}

/// A sweep that waits on a lock does not hold back the inbox polls that are due: the scheduler
/// queues them first, then sweeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweep_that_waits_does_not_hold_back_the_due_polls() -> R {
    use ownhealth_core::sources::{self, NewSource};
    let env = env().await?;
    // a test-only kind: the registry is process-wide, and no other test here makes such a source
    sources::register_poller("gadgetbridge", |c, s| Box::pin(idle_poller(c, s)));
    let mut c = env.pool().acquire().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(env.profile("alex"))
        .fetch_one(&mut *c)
        .await?;
    sources::create_source(
        &mut c,
        &NewSource {
            poll_seconds: Some(300),
            ..NewSource::new(household, "gadgetbridge", "Pulsera de Alex")
        },
    )
    .await?;
    // the sweep revokes and deletes on shl, so a lock on the table makes it wait
    let mut holder = env.pool().begin().await?;
    sqlx::query("lock table shl in exclusive mode")
        .execute(&mut *holder)
        .await?;
    let ctx = job_ctx(&env);
    let tick = tokio::spawn(async move { sources::scheduler_tick(&ctx).await });
    let mut queued = 0_i64;
    for _ in 0..40 {
        queued = sqlx::query_scalar("select count(*) from job where kind = $1")
            .bind(sources::POLL_JOB)
            .fetch_one(&mut *c)
            .await?;
        if queued > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    holder.commit().await?;
    tick.await??;
    assert_eq!(queued, 1, "the due poll waited behind the sweep");
    Ok(())
}

/// The id of the link labelled `label`.
async fn link_id(env: &Env, label: &str) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar("select id from shl where label = $1")
        .bind(label)
        .fetch_one(env.pool())
        .await?)
}

/// (revoked_reason, files left) of a link, read straight from the database: no list call, which
/// would end the link itself.
async fn ended(env: &Env, id: Uuid) -> anyhow::Result<(Option<String>, i64)> {
    Ok(sqlx::query_as(
        "select s.revoked_reason, (select count(*) from shl_file f where f.shl_id = s.id) from shl s where s.id = $1",
    )
    .bind(id)
    .fetch_one(env.pool())
    .await?)
}

/// A grant that ran out ended its creator's links at that moment, even when it is extended before
/// the scheduler or a list marks them: the extension (PUT /api/grants, an upsert) ends them first,
/// in the same transaction, so neither the link nor a file location it handed out comes back.
#[tokio::test]
async fn a_grant_extended_after_it_ran_out_brings_no_link_back() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let sam_id = env.user("sam").to_string();
    let (_, pl) = share(
        &mut sam,
        "lucia",
        json!({"label": "extended", "categories": ["read:labs"]}),
    )
    .await?;
    let id = link_id(&env, "extended").await?;
    let m = manifest(&env, &pl, None).await?;
    assert_eq!(m.status, StatusCode::OK);
    let loc = location(&m);
    assert_eq!(env.anon().get(&loc).await?.status, StatusCode::OK);
    let soon = (Utc::now() + chrono::Duration::seconds(2)).to_rfc3339();
    let grant = |expires_at: Option<String>| json!({"user_id": sam_id, "profile": "lucia", "role": "guardian", "expires_at": expires_at});
    let r = alex.put("/api/grants", &grant(Some(soon))).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(ended(&env, id).await?, (None, 1), "a control that can fail: still live");
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        ended(&env, id).await?,
        (None, 1),
        "no sweep and no list ran, so nothing marked it"
    );
    // extended with no list call and no scheduler pass in between
    let r = alex.put("/api/grants", &grant(None)).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(ended(&env, id).await?, (Some("access_changed".into()), 0));
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        env.anon().get(&loc).await?.status,
        StatusCode::NOT_FOUND,
        "the old file URL"
    );
    assert_eq!(
        state_of(&mut sam, "lucia", "extended").await?,
        (json!("revoked"), json!("access_changed"))
    );

    // the extension's transaction started before the grant ran out: the trigger reads the clock,
    // not the transaction's start
    share(&mut sam, "lucia", json!({"label": "slow extension"})).await?;
    let id = link_id(&env, "slow extension").await?;
    sqlx::query(
        "update profile_grant set expires_at = clock_timestamp() + interval '1 second' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    let mut tx = env.pool().begin().await?;
    sqlx::query("select now()").execute(&mut *tx).await?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    sqlx::query("update profile_grant set expires_at = null where user_id = $1 and profile_id = $2")
        .bind(env.user("sam"))
        .bind(env.profile("lucia"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(ended(&env, id).await?, (Some("access_changed".into()), 0));
    Ok(())
}

/// Each way a creator loses the right to share ends the link at that write, for good: once the
/// change is undone, the link still answers 404 and the list still says revoked. A role change, a
/// grant turned break-glass, a closed login and a deleted grant (DELETE /api/grants, then a fresh
/// grant). No list call runs between the change and its undo, because a list ends links itself.
#[tokio::test]
async fn every_lost_right_to_share_ends_the_link_for_good() -> R {
    let env = env().await?;
    let (sam_id, lucia) = (env.user("sam"), env.profile("lucia"));
    let mut alex = env.as_user(env.user("alex")).await?;
    let sql = |q: &'static str| {
        let pool = env.pool().clone();
        async move { sqlx::query(q).bind(sam_id).bind(lucia).execute(&pool).await.map(|_| ()) }
    };
    let changes: [(&str, &'static str, &'static str); 3] = [
        (
            "role",
            "update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2",
            "update profile_grant set role = 'guardian' where user_id = $1 and profile_id = $2",
        ),
        (
            "break-glass",
            "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
             where user_id = $1 and profile_id = $2",
            "update profile_grant set break_glass = false, expires_at = null where user_id = $1 and profile_id = $2",
        ),
        (
            "login",
            "update app_user set disabled_at = now() where id = $1 and $2::uuid is not null",
            "update app_user set disabled_at = null where id = $1 and $2::uuid is not null",
        ),
    ];
    for (label, change, undo) in changes {
        let mut sam = env.as_user(sam_id).await?;
        let (_, pl) = share(&mut sam, "lucia", json!({"label": label})).await?;
        let loc = location(&manifest(&env, &pl, None).await?);
        let id = link_id(&env, label).await?;
        sql(change).await?;
        assert_eq!(ended(&env, id).await?, (Some("access_changed".into()), 0), "{label}");
        sql(undo).await?;
        assert_eq!(
            manifest(&env, &pl, None).await?.status,
            StatusCode::NOT_FOUND,
            "{label}"
        );
        assert_eq!(env.anon().get(&loc).await?.status, StatusCode::NOT_FOUND, "{label}");
        let mut sam = env.as_user(sam_id).await?;
        assert_eq!(
            state_of(&mut sam, "lucia", label).await?,
            (json!("revoked"), json!("access_changed")),
            "{label}"
        );
    }
    // a deleted grant, then a fresh one (an INSERT, which no trigger watches)
    let mut sam = env.as_user(sam_id).await?;
    let (_, pl) = share(&mut sam, "lucia", json!({"label": "deleted grant"})).await?;
    let id = link_id(&env, "deleted grant").await?;
    let r = alex
        .delete(&format!("/api/grants?user_id={sam_id}&profile=lucia"))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(ended(&env, id).await?, (Some("access_changed".into()), 0));
    let r = alex
        .put(
            "/api/grants",
            &json!({"user_id": sam_id.to_string(), "profile": "lucia", "role": "guardian"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(manifest(&env, &pl, None).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        state_of(&mut sam, "lucia", "deleted grant").await?,
        (json!("revoked"), json!("access_changed"))
    );
    Ok(())
}

/// A manifest request that waits on the link's row lock past the creator's grant expiry is refused:
/// the grant's deadline is read on the clock once the lock is held, as the link's own is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_request_that_waits_past_the_grant_expiry_is_refused() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (made, pl) = share(&mut alex, "lucia", json!({})).await?;
    let id = made["link"]["id"].as_str().unwrap_or_default().to_string();
    let deadline = deadline_ahead(&env).await?;
    sqlx::query("update profile_grant set expires_at = $3 where user_id = $1 and profile_id = $2")
        .bind(env.user("alex"))
        .bind(env.profile("lucia"))
        .bind(deadline)
        .execute(env.pool())
        .await?;
    let mut holder = env.pool().begin().await?;
    sqlx::query("select 1 from shl where id = $1::uuid for update")
        .bind(&id)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let path = path_of(pl["url"].as_str().unwrap_or_default());
    let body = json!({"recipient": "Dr. Carmen Ortega, LabNorte"});
    let mut c = env.anon();
    let waiting = tokio::spawn(async move { c.send(Method::POST, &path, Some(&body), &[]).await });
    waits_past(env.pool(), holder_pid, deadline).await?;
    holder.commit().await?;
    let r = tokio::time::timeout(std::time::Duration::from_secs(60), waiting).await???;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    Ok(())
}

/// A link that already ran out stays listed as expired when a later lock or narrowing ends the
/// links around it: the rule ends only links that are still live.
#[tokio::test]
async fn an_expired_link_stays_expired_after_a_lock() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    share(&mut alex, "alex", json!({"label": "old", "categories": ["read:labs"]})).await?;
    sqlx::query("update shl set expires_at = now() - interval '1 second' where label = 'old'")
        .execute(env.pool())
        .await?;
    let mut c = env.pool().acquire().await?;
    set_locks(&mut c, env.profile("alex"), &scope_set(["read:labs"])).await?;
    assert_eq!(state_of(&mut alex, "alex", "old").await?.0, json!("expired"));
    Ok(())
}

/// A lock marks a link `locked` only when the lock is what ends it. A link whose grant already ran
/// out, ended by an unrelated lock before any sweep, says `access_changed`.
#[tokio::test]
async fn a_lock_names_itself_only_on_the_links_it_ends() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    share(
        &mut alex,
        "lucia",
        json!({"label": "lapsed", "categories": ["read:records"]}),
    )
    .await?;
    share(
        &mut alex,
        "lucia",
        json!({"label": "labs", "categories": ["read:labs"]}),
    )
    .await?;
    let id = link_id(&env, "lapsed").await?;
    sqlx::query(
        "update profile_grant set expires_at = clock_timestamp() + interval '1 second' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("alex"))
    .bind(env.profile("lucia"))
    .execute(env.pool())
    .await?;
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        ended(&env, id).await?,
        (None, 1),
        "a control that can fail: nothing marked it yet"
    );
    sqlx::query("update profile set locks = array['read:labs'] where id = $1")
        .bind(env.profile("lucia"))
        .execute(env.pool())
        .await?;
    assert_eq!(ended(&env, id).await?, (Some("access_changed".into()), 0));
    let labs = link_id(&env, "labs").await?;
    assert_eq!(
        ended(&env, labs).await?,
        (Some("locked".into()), 0),
        "the lock's own link"
    );
    Ok(())
}

/// The file is health data: no cache keeps it.
#[tokio::test]
async fn the_file_answer_is_never_cached() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let (_, pl) = share(&mut alex, "alex", json!({})).await?;
    let m = manifest(&env, &pl, None).await?;
    let f = env.anon().get(&location(&m)).await?;
    assert_eq!(f.status, StatusCode::OK);
    assert_eq!(f.header("cache-control"), "no-store");
    Ok(())
}

/// A link made with no `lang` takes the person's stored locale, a registry language (migration 1280
/// lets `app_user.locale` hold only planned languages, and every planned one is registered since the
/// beta languages joined).
#[tokio::test]
async fn a_link_with_no_lang_takes_a_registry_language() -> R {
    let env = env().await?;
    sqlx::query("update app_user set locale = $1 where id = $2")
        .bind("de")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post("/api/profiles/alex/shl", &json!({"label": "Dr", "days": 7}))
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let lang: String = sqlx::query_scalar("select lang from shl where label = $1")
        .bind("Dr")
        .fetch_one(env.pool())
        .await?;
    assert_eq!(lang, "de");
    assert!(ownhealth_core::langs::LANGS.contains(&lang.as_str()));
    Ok(())
}

#[tokio::test]
async fn doctor_summary_and_shared_health_links_exclude_cycle_records() -> R {
    use ownhealth_ingest_pdf::textcheck::assert_text_layer;

    let env = env().await?;
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(env.profile("alex"))
        .execute(env.pool())
        .await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let marker = "SyntheticCycleSentinel7f3a";
    let cycle = alex
        .post(
            "/api/profiles/alex/cycle",
            &json!({
                "date": "2026-09-01", "flow": "medium", "note": marker,
            }),
        )
        .await?;
    assert_eq!(cycle.status, StatusCode::CREATED, "{:?}", cycle.json);
    let id = cycle.json["id"].as_str().expect("cycle entry id");

    let summary = alex
        .post(
            "/api/profiles/alex/summary.pdf",
            &json!({
                "lang": "en", "specialty": "gp", "include_sensitive": true,
            }),
        )
        .await?;
    assert_eq!(summary.status, StatusCode::OK, "{:?}", summary.json);
    let text = assert_text_layer(&summary.bytes, |_| Ok(())).join("\n");
    assert!(text.contains("Doctor summary"), "{text}");
    assert!(!text.contains(marker), "{text}");
    assert!(!text.contains(id), "{text}");
    let audited: String =
        sqlx::query_scalar("select args_summary from audit_event where tool = 'POST /api/profiles/{p}/summary.pdf'")
            .fetch_one(env.pool())
            .await?;
    assert!(audited.contains("sensitive=1"), "{audited}");

    // The Share links screen uses this SMART Health Link and its recipient view.
    let (_, link) = share(&mut alex, "alex", json!({"lang": "en", "categories": ["read:records"]})).await?;
    let plaintext = open(&env, &link, None).await?;
    let bundle: Value = serde_json::from_slice(&plaintext)?;
    assert_eq!(bundle["resourceType"], "Bundle");
    let plaintext = String::from_utf8(plaintext)?;
    assert!(!plaintext.contains(marker));
    assert!(!plaintext.contains(id));
    Ok(())
}
