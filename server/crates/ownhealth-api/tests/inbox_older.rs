//! Who may name the older ClinVar release that a household's comparison needs (`/api/inboxes`). All data is made up.
#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_core::access::{create_user, set_grant};
use serde_json::json;
use support::Env;

#[tokio::test]
async fn only_a_person_who_manages_a_profile_of_the_household_names_the_older_release() -> anyhow::Result<()> {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post("/api/inboxes", &json!({"kind": "clinvar", "label": "ClinVar"}))
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let path = format!("/api/inboxes/{}", r.json["id"].as_str().unwrap_or_default());
    let ask = json!({"config": {"older_path": "/srv/clinvar/clinvar_20261005.vcf.gz"}});
    let reader = {
        let mut c = env.pool().acquire().await?;
        let user = create_user(&mut c, env.fam().household_id, "Noa Rivera", "en", None).await?;
        for (profile, role) in [("alex", "viewer"), ("lucia", "viewer"), ("carmen", "caregiver")] {
            set_grant(
                &mut c,
                user,
                env.profile(profile),
                role,
                None,
                Some(env.user("alex")),
                None,
            )
            .await?;
        }
        user
    };
    // a token of the person who may do it, for an agent
    let r = alex
        .post(
            "/api/tokens",
            &json!({"label": "agent", "profiles": ["alex"], "scopes": ["read:summary", "read:genome"], "days": 30}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let bearer = format!(
        "Bearer {}",
        r.json["secret"]
            .as_str()
            .or(r.json["plaintext"].as_str())
            .unwrap_or_default()
    );
    let sync = format!("{path}/sync");
    let mut noa = env.as_user(reader).await?;
    let mut agent = env.anon();
    let mut nobody = env.anon();
    for (method, path, body) in [(Method::PATCH, &path, Some(&ask)), (Method::POST, &sync, None)] {
        let r = noa.send(method.clone(), path, body, &[]).await?;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "a reader, {method} {path}: {}", r.json);
        let r = agent
            .send(method.clone(), path, body, &[("authorization", &bearer)])
            .await?;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "an agent, {method} {path}: {}", r.json);
        let r = nobody.send(method.clone(), path, body, &[]).await?;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "nobody, {method} {path}: {}",
            r.json
        );
    }
    assert_eq!(
        env.scalar_i64("select count(*) from source where config ? 'older_path'")
            .await?,
        0
    );
    assert_eq!(
        env.scalar_i64("select count(*) from job where kind = 'source.poll'")
            .await?,
        0
    );
    // The source is the household's: whoever manages one of its profiles manages the source (as for each such source).
    let mut sam = env.as_user(env.user("sam")).await?;
    for person in [&mut alex, &mut sam] {
        let r = person.send(Method::PATCH, &path, Some(&ask), &[]).await?;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    }
    let bad = json!({"config": {"older_path": "clinvar_20261005.vcf.gz"}});
    let r = alex.send(Method::PATCH, &path, Some(&bad), &[]).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.json);
    Ok(())
}
