//! What a hosted household may use of the server it lives on. The household that runs the server uses
//! all of it; a household founded through a link uses only what the operator gave it: the server's own
//! network, its disk, a drop folder of its own, the imaging server. The check runs when a source is
//! saved and again each time a worker runs it, so taking something back stops the next run. The audit
//! log's verdict a household sees covers its own entries only. Synthetic people only.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_core::jobs::{self, JobContext};
use ownhealth_core::{instance, sources};
use serde_json::{Value, json};
use support::{Client, Env, LAN};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Hosted {
    user: Uuid,
    household: Uuid,
    profile: Uuid,
}

/// Alex (the operator) issues a link and Noa founds the Ferrer household with it.
async fn enroll_noa(env: &Env, alex: &mut Client) -> anyhow::Result<Hosted> {
    let link = alex
        .post(
            "/api/instance/enrollments",
            &json!({"display_name": "Noa Ferrer", "locale": "en"}),
        )
        .await?;
    assert_eq!(link.status, StatusCode::CREATED, "{:?}", link.json);
    let code = link.json["code"].as_str().unwrap_or_default().to_string();
    let r = env
        .anon_at(LAN)
        .post(
            "/api/auth/household-enroll/password",
            &json!({
                "code": code, "password": "a long synthetic pass", "display_name": "Noa Ferrer",
                "household_name": "Ferrer", "locale": "en", "birth_date": "1990-03-04",
                "sex_at_birth": "female", "country": "es",
            }),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let user = Uuid::parse_str(r.json["user_id"].as_str().unwrap_or_default())?;
    let (household, profile): (Uuid, Uuid) =
        sqlx::query_as("select p.household_id, p.id from profile p where p.user_id = $1")
            .bind(user)
            .fetch_one(env.pool())
            .await?;
    Ok(Hosted {
        user,
        household,
        profile,
    })
}

fn nightscout(profile: Uuid, base_url: &str) -> Value {
    json!({"kind": "nightscout", "label": "Glucose", "profile_id": profile, "config": {"base_url": base_url}})
}

fn folder(profile: Uuid, subdir: &str) -> Value {
    json!({"kind": "folder", "label": "Scans", "profile_id": profile, "config": {"subdir": subdir}})
}

fn refused(r: &support::Resp, code: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    assert_eq!(r.code(), code, "{:?}", r.json);
}

fn created(r: &support::Resp) -> Uuid {
    assert!(r.status.is_success(), "{} {:?}", r.status, r.json);
    Uuid::parse_str(r.json["id"].as_str().unwrap_or_default()).unwrap_or_default()
}

async fn grant(alex: &mut Client, household: Uuid, private_network: bool, drop_dir: Option<&str>) -> R {
    let r = alex
        .put(
            &format!("/api/instance/households/{household}/host-access"),
            &json!({"private_network": private_network, "local_files": false, "drop_dir": drop_dir, "imaging": false}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    Ok(())
}

#[tokio::test]
async fn a_hosted_household_uses_only_what_the_operator_gave_it() -> R {
    let mut env = Env::new(true).await?;
    env.settings.inbox_dir = Some(env.dir.path().join("inbox"));
    let mut alex = env.as_user(env.user("alex")).await?;
    let noa = enroll_noa(&env, &mut alex).await?;
    let mut noa_c = env.as_user(noa.user).await?;

    // nothing of the host until the operator says so: not the server's network, not a drop folder
    refused(
        &noa_c
            .post("/api/inboxes", &nightscout(noa.profile, "https://192.168.1.50"))
            .await?,
        "host_access",
    );
    refused(
        &noa_c.post("/api/inboxes", &folder(noa.profile, "homes/noa")).await?,
        "host_access",
    );
    // a service on the internet needs nothing from the host
    created(
        &noa_c
            .post("/api/inboxes", &nightscout(noa.profile, "https://ns.ferrer.example"))
            .await?,
    );
    // the household that runs the server keeps everything
    created(
        &alex
            .post("/api/inboxes", &nightscout(env.profile("alex"), "https://192.168.1.60"))
            .await?,
    );
    created(
        &alex
            .post("/api/inboxes", &folder(env.profile("alex"), "rivera"))
            .await?,
    );

    // what each household may use is the operator's to set, never a household owner's
    refused(&noa_c.get("/api/instance").await?, "operator_only");
    refused(
        &noa_c
            .put(
                &format!("/api/instance/households/{}/host-access", noa.household),
                &json!({"private_network": true, "local_files": true, "drop_dir": "", "imaging": true}),
            )
            .await?,
        "operator_only",
    );
    let overview = alex.get("/api/instance").await?;
    assert_eq!(overview.status, StatusCode::OK, "{:?}", overview.json);
    assert_eq!(overview.json["hosts_households"], true);
    let ferrer = overview.json["households"]
        .as_array()
        .and_then(|h| h.iter().find(|h| h["id"] == json!(noa.household)))
        .cloned()
        .unwrap_or_default();
    assert_eq!(ferrer["host_access"]["private_network"], false);
    assert_eq!(ferrer["host_access"]["drop_dir"], Value::Null);
    assert_eq!(ferrer["yours"], false);
    // a drop folder that overlaps the operator's own household's is refused
    let r = alex
        .put(
            &format!("/api/instance/households/{}/host-access", noa.household),
            &json!({"private_network": false, "local_files": false, "drop_dir": "", "imaging": false}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);

    // the operator first narrows their own household to a folder of its own, then gives the hosted
    // household the network and another folder; it uses them, and only inside its folder
    let r = alex
        .put(
            &format!("/api/instance/households/{}/host-access", env.fam().household_id),
            &json!({"private_network": true, "local_files": true, "drop_dir": "rivera", "imaging": true}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    grant(&mut alex, noa.household, true, Some("homes/noa")).await?;
    let private = created(
        &noa_c
            .post("/api/inboxes", &nightscout(noa.profile, "https://192.168.1.50"))
            .await?,
    );
    created(
        &noa_c
            .post("/api/inboxes", &folder(noa.profile, "homes/noa/scans"))
            .await?,
    );
    refused(
        &noa_c.post("/api/inboxes", &folder(noa.profile, "homes")).await?,
        "host_access",
    );
    refused(
        &noa_c.post("/api/inboxes", &folder(noa.profile, "rivera")).await?,
        "host_access",
    );

    // taken back: the saved source stops at its next run, before the worker reaches the network
    grant(&mut alex, noa.household, false, Some("homes/noa")).await?;
    sources::register();
    let mut c = env.pool().acquire().await?;
    sources::enqueue_poll(&mut c, private).await?;
    let ctx = JobContext::new(env.rt.pool.clone(), env.rt.settings.clone(), env.rt.blobs.clone());
    jobs::drain(&ctx, "core", 10, None).await?;
    let (status, error): (Option<String>, Option<String>) =
        sqlx::query_as("select status, error from source_run where source_id = $1 order by id desc limit 1")
            .bind(private)
            .fetch_one(env.pool())
            .await?;
    assert_eq!(status.as_deref(), Some("error"));
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("has not let your household use")),
        "{error:?}"
    );
    // and saving it again is refused the same way
    refused(
        &noa_c
            .send(
                Method::PATCH,
                &format!("/api/inboxes/{private}"),
                Some(&json!({"config": {"base_url": "https://192.168.1.51"}, "secret": "a fresh token"})),
                &[],
            )
            .await?,
        "host_access",
    );
    Ok(())
}

#[tokio::test]
async fn imaging_and_the_audit_verdict_are_the_households_own() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let noa = enroll_noa(&env, &mut alex).await?;
    let mut noa_c = env.as_user(noa.user).await?;

    // the imaging server belongs to the operator's household until the operator moves it
    let mut c = env.pool().acquire().await?;
    assert!(instance::require_imaging(&mut c, env.fam().household_id).await.is_ok());
    let e = instance::require_imaging(&mut c, noa.household).await.err();
    assert_eq!(e.as_ref().and_then(|e| e.access_code()), Some("host_access"), "{e:?}");

    // the whole log's verdict is the operator's; a household sees the verdict on its own entries
    refused(&noa_c.get("/api/audit/chain").await?, "operator_only");
    let mine = noa_c.get("/api/audit/integrity").await?;
    assert_eq!(mine.status, StatusCode::OK, "{:?}", mine.json);
    assert_eq!(mine.json["ok"], true);
    let n = mine.json["entries"].as_i64().unwrap_or_default();
    let theirs = alex.get("/api/audit/integrity").await?.json["entries"]
        .as_i64()
        .unwrap_or_default();
    // the operator's household writes more entries: the household's own count does not move
    let r = alex
        .post(
            "/api/instance/enrollments",
            &json!({"display_name": "Ivo Serra", "locale": "en"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    assert_eq!(
        noa_c.get("/api/audit/integrity").await?.json["entries"].as_i64(),
        Some(n)
    );
    let after = alex.get("/api/audit/integrity").await?.json["entries"]
        .as_i64()
        .unwrap_or_default();
    assert!(after > theirs, "{after} > {theirs}");
    Ok(())
}
