//! v0.2 the source registry over REST (`/api/inboxes`): a manager adds, changes and removes sources;
//! secrets are sealed and never come back; a push token needs step-up; another household sees nothing.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_core::Runtime;
use ownhealth_core::demo::create_rivera_family;
use serde_json::{Value, json};
use support::Env;

type R = anyhow::Result<()>;

const IMAP_PASS: &str = "app-pass-registry-7Qx";
/// 32 bytes of 0x09, base64.
const KEY: &str = "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk=";

async fn env() -> anyhow::Result<Env> {
    let mut env = Env::new(true).await?;
    env.settings.secrets_key = Some(KEY.into());
    // the watched folder is on, as Compose sets it
    env.settings.inbox_dir = Some(env.dir.path().join("inbox"));
    env.rt = Runtime::with_pool(env.settings.clone(), env.db.pool.clone())?;
    Ok(env)
}

/// With the watched folder off (no OWNHEALTH_INBOX_DIR), a new folder source is refused before it
/// is stored, by name, as the UI says before the form: it would never read a file. A folder source
/// made while the folder was on stays editable, so a manager can rename it or turn it off.
#[tokio::test]
async fn a_folder_source_needs_the_watched_folder_on() -> R {
    let mut env = env().await?;
    let mut on = env.as_user(env.user("alex")).await?;
    let r = on
        .post(
            "/api/inboxes",
            &json!({"kind": "folder", "label": "Escáner", "config": {"subdir": "scanner"}}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();

    env.settings.inbox_dir = None;
    let mut off = env.as_user(env.user("alex")).await?;
    let r = off
        .post(
            "/api/inboxes",
            &json!({"kind": "folder", "label": "Otro escáner", "config": {"subdir": "otro"}}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["detail"]["code"].clone()),
        (StatusCode::SERVICE_UNAVAILABLE, json!("inbox_folder_off")),
        "{}",
        r.json
    );
    assert!(
        r.json["detail"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("OWNHEALTH_INBOX_DIR")),
        "{}",
        r.json
    );
    assert_eq!(
        env.scalar_i64("select count(*) from source where kind = 'folder'")
            .await?,
        1
    );
    // other kinds still add
    let r = off.post("/api/inboxes", &mailbox()).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    // the existing folder source still changes and turns off
    let r = off
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{id}"),
            Some(&json!({"label": "Escáner viejo", "enabled": false})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (r.json["label"].as_str(), r.json["enabled"].as_bool()),
        (Some("Escáner viejo"), Some(false))
    );
    Ok(())
}

fn mailbox() -> Value {
    json!({"kind": "email", "label": "Correo de salud", "secret": IMAP_PASS,
           "config": {"host": "imap.rivera.example", "port": 993, "tls": "implicit", "username": "salud.rivera"}})
}

/// A response that shows a source (or a list of them) holds neither the secret nor its handles.
fn no_secret_in(r: &support::Resp, secret: &str) {
    assert!(
        !String::from_utf8_lossy(&r.bytes).contains(secret),
        "the secret is in the answer"
    );
    let rows = match r.json.as_array() {
        Some(a) => a.clone(),
        None => vec![r.json.clone()],
    };
    assert!(!rows.is_empty(), "no source in the answer: {}", r.json);
    for row in rows {
        for hidden in ["secret_id", "cursor", "token_sha256", "secret", "password", "token"] {
            assert!(row.get(hidden).is_none(), "{hidden} leaked: {row}");
        }
    }
}

#[tokio::test]
async fn a_manager_adds_changes_and_removes_a_mailbox() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;

    let r = c.post("/api/inboxes", &mailbox()).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    // no poll interval in the body: the kind's default, which the 2-minute email target needs
    assert_eq!(r.json["poll_seconds"], 60);
    assert_eq!(r.json["has_secret"], true);
    assert_eq!(r.json["quarantined"], 0);
    for hidden in ["secret_id", "cursor", "token_sha256", "secret"] {
        assert!(r.json.get(hidden).is_none(), "{hidden} leaked: {}", r.json);
    }
    assert!(!String::from_utf8_lossy(&r.bytes).contains(IMAP_PASS));
    let sealed = env
        .scalar_i64("select count(*) from secret where purpose = 'imap_password'")
        .await?;
    assert_eq!(sealed, 1);
    let plain: i64 = sqlx::query_scalar("select count(*) from secret where position($1::bytea in ciphertext) > 0")
        .bind(IMAP_PASS.as_bytes())
        .fetch_one(env.pool())
        .await?;
    assert_eq!(plain, 0, "the password is stored in the clear");

    let list = c.get("/api/inboxes").await?;
    assert_eq!(list.status, StatusCode::OK);
    let row = list
        .json
        .as_array()
        .and_then(|a| a.iter().find(|s| s["id"] == id.as_str()));
    assert_eq!(row.map(|s| s["kind"].clone()), Some(json!("email")));
    // The list and the detail never carry the secret or its handles, as the create answer does not.
    let one = c.get(&format!("/api/inboxes/{id}")).await?;
    assert_eq!(one.status, StatusCode::OK);
    no_secret_in(&list, IMAP_PASS);
    no_secret_in(&one, IMAP_PASS);

    // a new password replaces the sealed one in place; an absent one keeps it
    let r = c
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{id}"),
            Some(&json!({"label": "Buzón", "secret": "otra-clave", "poll_seconds": 120})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        (r.json["label"].as_str(), r.json["poll_seconds"].as_i64()),
        (Some("Buzón"), Some(120))
    );
    assert_eq!(env.scalar_i64("select count(*) from secret").await?, 1);
    no_secret_in(&r, "otra-clave");
    no_secret_in(&c.get("/api/inboxes").await?, "otra-clave");
    no_secret_in(&c.get(&format!("/api/inboxes/{id}")).await?, "otra-clave");

    // "sync now" queues one poll job
    let r = c.post0(&format!("/api/inboxes/{id}/sync")).await?;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.json);
    assert!(r.json["job_id"].is_i64());
    let r = c.get(&format!("/api/inboxes/{id}/runs?limit=5")).await?;
    assert_eq!((r.status, r.json.as_array().map(Vec::len)), (StatusCode::OK, Some(0)));

    let r = c.delete(&format!("/api/inboxes/{id}")).await?;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        env.scalar_i64("select count(*) from secret").await?,
        0,
        "the sealed password stays"
    );
    assert_eq!(env.scalar_i64("select count(*) from source").await?, 0);
    let r = c.get(&format!("/api/inboxes/{id}")).await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn a_broken_source_is_refused_when_saved() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let alex = env.profile("alex").to_string();
    for (body, why) in [
        (
            json!({"kind": "email", "label": "x", "config": {"host": "h", "port": 993, "tls": true, "username": "u"}}),
            "tls",
        ),
        (
            json!({"kind": "email", "label": "x", "config": {"host": "h", "port": 993, "tls": "implicit"}}),
            "no user",
        ),
        (
            json!({"kind": "folder", "label": "x", "config": {"subdir": "../etc"}}),
            "climbs out",
        ),
        (
            json!({"kind": "paperless", "label": "x", "profile_id": alex, "config": {"base_url": "ftp://p", "health_tag": "health"}}),
            "scheme",
        ),
        (
            json!({"kind": "nightscout", "label": "x", "config": {"base_url": "https://ns.rivera.example"}}),
            "no profile",
        ),
        (
            json!({"kind": "nightscout", "label": "x", "profile_id": alex, "config": {"url": "nope"}}),
            "url",
        ),
        (
            json!({"kind": "nightscout", "label": "x", "profile_id": alex, "config": {"base_url": "http://127.0.0.1:9"}}),
            "plain http without the local-network option",
        ),
        (
            json!({"kind": "paperless", "label": "x", "profile_id": alex, "config": {"base_url": "http://paperless.example", "health_tag": "health"}}),
            "plain http without the local-network option",
        ),
        (
            json!({"kind": "health_auto_export", "label": "x", "profile_id": alex, "secret": "s"}),
            "no secret kind",
        ),
        (json!({"kind": "teletype", "label": "x"}), "kind"),
        (json!({"kind": "folder", "label": " "}), "label"),
        (json!({"kind": "folder", "label": "x", "poll_seconds": 5}), "poll"),
    ] {
        let r = c.post("/api/inboxes", &body).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {}", r.json);
    }
    assert_eq!(env.scalar_i64("select count(*) from source").await?, 0);

    // the keys each lane reads are accepted, with the kind's default interval
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "nightscout", "label": "Sensor de Lucía", "profile_id": env.profile("lucia"),
                    "secret": "ns-token", "config": {"base_url": "https://ns.rivera.example"}}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["poll_seconds"].as_i64()),
        (StatusCode::CREATED, Some(300))
    );
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "folder", "label": "Escáner", "config": {"subdir": "scanner"}}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["poll_seconds"].as_i64()),
        (StatusCode::CREATED, Some(60))
    );
    // a push kind is never polled
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "shortcut", "label": "Atajo", "profile_id": alex}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["poll_seconds"].clone()),
        (StatusCode::CREATED, Value::Null)
    );
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    let r = c.post0(&format!("/api/inboxes/{id}/sync")).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[tokio::test]
async fn a_push_token_needs_step_up_and_then_works() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "health_auto_export", "label": "iPhone de Alex", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();

    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale.post0(&format!("/api/inboxes/{id}/token")).await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));

    let r = c.post0(&format!("/api/inboxes/{id}/token")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let token = r.json["token"].as_str().unwrap_or_default().to_string();
    let prefix = r.json["prefix"].as_str().unwrap_or_default();
    assert!(
        token.starts_with(prefix) && prefix.starts_with("oh_ing_") && prefix.len() == 15,
        "{prefix}"
    );
    let listed = c.get(&format!("/api/inboxes/{id}")).await?;
    assert_eq!(listed.json["token_prefix"], prefix);
    assert!(!String::from_utf8_lossy(&listed.bytes).contains(&token));

    let bearer = format!("Bearer {token}");
    let r = env
        .anon()
        .send(
            Method::POST,
            "/api/ingest/health-auto-export",
            Some(&json!({"data": {"metrics": []}})),
            &[("authorization", &bearer)],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    Ok(())
}

#[tokio::test]
async fn only_managers_of_the_household_reach_its_sources() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "shortcut", "label": "Atajo", "profile_id": env.profile("alex")}),
        )
        .await?;
    let id = r.json["id"].as_str().unwrap_or_default().to_string();

    // alex is only a caregiver of carmen: he cannot point a source at her profile
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "shortcut", "label": "Atajo", "profile_id": env.profile("carmen")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);

    // a person of another household gets 404 for every route of this source
    let other = {
        let mut conn = env.pool().acquire().await?;
        create_rivera_family(&mut conn, "Otra casa").await?
    };
    let mut o = env.as_user(other.user("alex")).await?;
    let list = o.get("/api/inboxes").await?;
    assert_eq!(list.json, json!([]));
    for (method, path) in [
        (Method::GET, format!("/api/inboxes/{id}")),
        (Method::PATCH, format!("/api/inboxes/{id}")),
        (Method::DELETE, format!("/api/inboxes/{id}")),
        (Method::GET, format!("/api/inboxes/{id}/runs")),
        (Method::POST, format!("/api/inboxes/{id}/token")),
        (Method::POST, format!("/api/inboxes/{id}/sync")),
        (Method::GET, "/api/inboxes/not-a-uuid".to_string()),
    ] {
        let body = (method == Method::PATCH).then(|| json!({"label": "mía"}));
        let r = o.send(method.clone(), &path, body.as_ref(), &[]).await?;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} {path}: {}", r.json);
    }
    assert_eq!(
        env.scalar_i64("select count(*) from source where label = 'Atajo'")
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn changing_where_a_secret_goes_needs_step_up_and_the_secret_again() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let r = c.post("/api/inboxes", &mailbox()).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    let path = format!("/api/inboxes/{id}");
    let cfg = |host: &str, authserv: Option<&str>| {
        json!({"host": host, "port": 993, "tls": "implicit", "username": "salud.rivera",
               "trusted_authserv_id": authserv})
    };

    // a session past its step-up window cannot point the password at another host, nor trust
    // another receiving server's Authentication-Results
    let mut stale = env.stale(env.user("alex")).await?;
    for (config, why) in [
        (cfg("imap.evil.example", None), "host"),
        (cfg("imap.rivera.example", Some("evil.example")), "authserv-id"),
    ] {
        let r = stale
            .send(
                Method::PATCH,
                &path,
                Some(&json!({"config": config, "secret": "nueva"})),
                &[],
            )
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::FORBIDDEN, "step_up_required"),
            "{why}: {}",
            r.json
        );
    }
    // a label change needs no step-up
    let r = stale
        .send(Method::PATCH, &path, Some(&json!({"label": "Buzón"})), &[])
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);

    // with step-up, a new host still needs the password typed again
    let r = c
        .send(
            Method::PATCH,
            &path,
            Some(&json!({"config": cfg("imap.evil.example", None)})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    let host: Option<String> = sqlx::query_scalar("select config->>'host' from source")
        .fetch_one(env.pool())
        .await?;
    assert_eq!(host.as_deref(), Some("imap.rivera.example"));
    // the same host with a new authserv-id keeps the stored password
    let r = c
        .send(
            Method::PATCH,
            &path,
            Some(&json!({"config": cfg("imap.rivera.example", Some("mx.rivera.example"))})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = c
        .send(
            Method::PATCH,
            &path,
            Some(&json!({"config": cfg("imap2.rivera.example", None), "secret": "otra-clave"})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);

    // the same for a Paperless token
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "paperless", "label": "Paperless", "secret": "pl-token",
                    "config": {"base_url": "https://paperless.rivera.example", "health_tag": "health"}}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let pid = r.json["id"].as_str().unwrap_or_default().to_string();
    let moved = json!({"config": {"base_url": "https://paperless.evil.example", "health_tag": "health"}});
    let r = stale
        .send(Method::PATCH, &format!("/api/inboxes/{pid}"), Some(&moved), &[])
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));
    let r = c
        .send(Method::PATCH, &format!("/api/inboxes/{pid}"), Some(&moved), &[])
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    Ok(())
}

#[tokio::test]
async fn a_paperless_tag_cannot_route_into_a_profile_the_caller_does_not_manage() -> R {
    let env = env().await?;
    // alex owns his profile and guards lucía's, but is only a caregiver of carmen's
    let mut alex = env.as_user(env.user("alex")).await?;
    let config = |profile: uuid::Uuid| {
        json!({"base_url": "https://paperless.rivera.example", "health_tag": "health",
               "profile_by_tag": {"7": profile}})
    };
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "paperless", "label": "Paperless", "secret": "pl-token",
                    "config": config(env.profile("carmen"))}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    assert_eq!(env.scalar_i64("select count(*) from source").await?, 0);

    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "paperless", "label": "Paperless", "secret": "pl-token",
                    "config": config(env.profile("lucia"))}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{id}"),
            Some(&json!({"config": config(env.profile("carmen"))})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    let mapped: Option<String> = sqlx::query_scalar("select config->'profile_by_tag'->>'7' from source")
        .fetch_one(env.pool())
        .await?;
    assert_eq!(mapped, Some(env.profile("lucia").to_string()));
    Ok(())
}

#[tokio::test]
async fn two_folder_sources_never_read_the_same_folder() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let folder = |profile: &str, subdir: Option<&str>| {
        let mut b = json!({"kind": "folder", "label": "Escáner", "profile_id": env.profile(profile)});
        if let Some(s) = subdir {
            b["config"] = json!({"subdir": s});
        }
        b
    };
    let r = alex.post("/api/inboxes", &folder("alex", Some("escaner-alex"))).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let alex_id = r.json["id"].as_str().unwrap_or_default().to_string();
    // the same folder, a folder inside it, or the root around it would take Alex's drops for Sam
    for (subdir, why) in [
        (Some("escaner-alex"), "the same folder"),
        (Some("escaner-alex/hojas"), "inside"),
        (None, "the root around it"),
    ] {
        let r = sam.post("/api/inboxes", &folder("sam", subdir)).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {}", r.json);
    }
    let r = sam.post("/api/inboxes", &folder("sam", Some("escaner-sam"))).await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let sam_id = r.json["id"].as_str().unwrap_or_default().to_string();
    let r = sam
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{sam_id}"),
            Some(&json!({"config": {"subdir": "escaner-alex"}})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    // a source saved again with its own folder is not in its own way
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{alex_id}"),
            Some(&json!({"config": {"subdir": "escaner-alex"}})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(env.scalar_i64("select count(*) from source").await?, 2);
    Ok(())
}

/// A phone's push inbox and a Nightscout site stay with the person and the site they were set up for:
/// the phone keeps sending the first person's readings, and the cursor would skip the new site's
/// history. Another person or another site is a new connection; the old one keeps its history and can
/// still be renamed, slowed or switched off.
#[tokio::test]
async fn a_personal_feed_keeps_its_person_and_its_site() -> R {
    let env = env().await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "health_auto_export", "label": "iPhone de Alex", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let phone = r.json["id"].as_str().unwrap_or_default().to_string();
    let r = alex
        .post(
            "/api/inboxes",
            &json!({"kind": "nightscout", "label": "Sensor de Lucía", "profile_id": env.profile("lucia"),
                    "secret": "ns-token", "config": {"base_url": "https://ns.rivera.example"}}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let site = r.json["id"].as_str().unwrap_or_default().to_string();

    // The phone has already delivered a batch, and the site has a watermark.
    let mut conn = env.pool().acquire().await?;
    let phone_id = phone.parse()?;
    let site_id = site.parse()?;
    let run = ownhealth_core::sources::begin_run(&mut conn, phone_id, "push", None).await?;
    let cursor = json!({"date_ms": 1_735_689_600_000i64});
    ownhealth_core::sources::save_cursor(&mut conn, site_id, &cursor).await?;

    // alex manages both profiles, and still cannot send his phone's readings to lucía
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{phone}"),
            Some(&json!({"profile_id": env.profile("lucia")})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json);
    assert!(
        r.json["detail"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("new connection"),
        "{}",
        r.json
    );
    // nor read another site into lucía's sensor history: without its token the answer is that the site
    // cannot change, not a request for a password that would not help
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{site}"),
            Some(&json!({"config": {"base_url": "https://ns2.rivera.example"}})),
            &[],
        )
        .await?;
    assert_eq!(
        (r.status, r.json["detail"]["message"].as_str()),
        (
            StatusCode::CONFLICT,
            Some(ownhealth_core::sources::FEED_KEEPS_ITS_BINDING)
        ),
        "{}",
        r.json
    );
    // and even with that site's token
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{site}"),
            Some(&json!({"config": {"base_url": "https://ns2.rivera.example"}, "secret": "ns2-token"})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json);
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{site}"),
            Some(&json!({"profile_id": env.profile("alex")})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.json);
    let bound: Vec<(String, Option<uuid::Uuid>, Option<String>)> =
        sqlx::query_as("select kind, profile_id, config->>'base_url' from source order by kind")
            .fetch_all(env.pool())
            .await?;
    assert_eq!(
        bound,
        [
            ("health_auto_export".into(), Some(env.profile("alex")), None),
            (
                "nightscout".into(),
                Some(env.profile("lucia")),
                Some("https://ns.rivera.example".into())
            ),
        ]
    );

    assert_eq!(
        ownhealth_core::sources::get_source(&mut conn, site_id)
            .await?
            .and_then(|s| s.cursor),
        Some(cursor)
    );
    let runs = ownhealth_core::sources::list_runs(&mut conn, phone_id, 10).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run);

    // everything else still changes, and saving the same person and site again is no move
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{phone}"),
            Some(&json!({"label": "iPhone viejo", "profile_id": env.profile("alex"), "enabled": false})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = alex
        .send(
            Method::PATCH,
            &format!("/api/inboxes/{site}"),
            Some(&json!({"config": {"base_url": "https://ns.rivera.example"}, "poll_seconds": 600})),
            &[],
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    Ok(())
}

/// Wait until a backend waits for a lock that backend `blocker` holds.
async fn wait_for_lock(pool: &sqlx::PgPool, blocker: i32) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            if waiting {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no lock wait behind backend {blocker}"))?
}

/// A phone push whose inbox is switched off while the push waits is refused, stores nothing, and its
/// run says why: the inbox screen shows the reason, not an internal error.
#[tokio::test]
async fn a_push_refused_because_its_inbox_was_switched_off_records_why() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "health_auto_export", "label": "iPhone de Alex", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    let source: uuid::Uuid = id.parse()?;
    let r = c.post0(&format!("/api/inboxes/{id}/token")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let bearer = format!("Bearer {}", r.json["token"].as_str().unwrap_or_default());

    // switched off in a transaction that has not committed: the push passes its token check, then
    // waits for the inbox row
    let mut off = env.pool().begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *off)
        .await?;
    sqlx::query("update source set enabled = false where id = $1")
        .bind(source)
        .execute(&mut *off)
        .await?;
    let body = json!({"data": {"metrics": [{"name": "heart_rate", "units": "count/min",
        "data": [{"date": "2026-10-01 08:00:00 +0200", "Avg": 61}]}]}});
    let mut phone = env.anon();
    let headers = [("authorization", bearer.as_str())];
    let switch_off = async {
        wait_for_lock(env.pool(), blocker).await?;
        off.commit().await?;
        anyhow::Ok(())
    };
    let (pushed, switched) = tokio::join!(
        phone.send(Method::POST, "/api/ingest/health-auto-export", Some(&body), &headers,),
        switch_off,
    );
    switched?;
    let r = pushed?;
    assert_eq!(
        (r.status, r.json["detail"]["message"].as_str()),
        (StatusCode::CONFLICT, Some(ownhealth_core::sources::STALE_DELIVERY)),
        "{}",
        r.json
    );
    let (status, error): (String, Option<String>) =
        sqlx::query_as("select status, error from source_run where source_id = $1 order by id desc limit 1")
            .bind(source)
            .fetch_one(env.pool())
            .await?;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("error", Some(ownhealth_core::sources::STALE_DELIVERY))
    );
    let items: i64 = sqlx::query_scalar("select count(*) from source_item where source_id = $1")
        .bind(source)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(items, 0);
    use sha2::Digest as _;
    let sha: String = sha2::Sha256::digest(serde_json::to_vec(&body)?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(
        !env.rt
            .blobs
            .exists(ownhealth_core::blobs::BlobOwner::Profile(env.profile("alex")), &sha)
    );
    Ok(())
}

/// A new secret for a source waits for a deletion of the source's profile, which removes the source
/// and its secret: the change then finds no source.
#[tokio::test]
async fn a_new_secret_waits_for_the_deletion_of_its_profile() -> R {
    let env = env().await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let lucia = env.profile("lucia");
    let r = c
        .post(
            "/api/inboxes",
            &json!({"kind": "nightscout", "label": "Sensor de Lucía", "profile_id": lucia,
                    "secret": "ns-token", "config": {"base_url": "https://ns.rivera.example"}}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let id = r.json["id"].as_str().unwrap_or_default().to_string();
    let mut deleting = env.pool().begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(lucia)
        .fetch_one(&mut *deleting)
        .await?;
    let delete = async {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_stat_activity where datname = current_database() \
                     and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
                )
                .bind(holder)
                .fetch_one(env.pool())
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the secret change did not wait for the profile deletion"))??;
        // The change has written nothing the deletion needs.
        sqlx::query("select id from secret for update nowait")
            .execute(&mut *deleting)
            .await?;
        ownhealth_auth::household::delete_profile(&mut deleting, lucia)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        deleting.commit().await?;
        anyhow::Ok(())
    };
    let (path, body) = (format!("/api/inboxes/{id}"), json!({"secret": "ns-token-2"}));
    let patch = c.send(Method::PATCH, &path, Some(&body), &[]);
    let (patched, deleted) = tokio::join!(patch, delete);
    deleted?;
    let r = patched?;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.json);
    assert_eq!(env.scalar_i64("select count(*) from secret").await?, 0);
    Ok(())
}
