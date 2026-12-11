//! An independent household on the same server: the operator issues a single-use link, the person who
//! opens it founds a household of their own (login, own profile as owner, its data key), and neither
//! household can reach the other. The full route and tool walk is
//! `crates/ownhealth/tests/household_isolation.rs`. Synthetic people only.

#[path = "auth_support.rs"]
mod support;

use axum::http::StatusCode;
use ownhealth_auth::household;
use ownhealth_auth::testing::SoftKey;
use ownhealth_core::access::set_grant;
use serde_json::{Value, json};
use support::{Client, Env, LAN};
use uuid::Uuid;

type R = anyhow::Result<()>;

const PW: &str = "a long synthetic pass";

/// Alex (the founder of the Rivera household, so the operator) issues a link for Noa.
async fn issue(client: &mut Client) -> anyhow::Result<Value> {
    let r = client
        .post(
            "/api/household/enrollments",
            &json!({"display_name": "Noa Ferrer", "locale": "en"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    Ok(r.json)
}

fn noa(code: &str) -> Value {
    json!({
        "code": code, "password": PW, "display_name": "Noa Ferrer", "household_name": "Ferrer",
        "locale": "en", "birth_date": "1990-03-04", "sex_at_birth": "female", "country": "es",
    })
}

async fn count(env: &Env, sql: &str) -> anyhow::Result<i64> {
    env.scalar_i64(sql).await
}

#[tokio::test]
async fn the_operator_issues_a_link_and_the_friend_founds_a_household_of_their_own() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let link = issue(&mut alex).await?;
    let code = link["code"].as_str().unwrap_or_default().to_string();
    assert!(
        link["url"]
            .as_str()
            .unwrap_or_default()
            .ends_with(&format!("/join?code={code}"))
    );
    assert_eq!(link["expires_in_days"], 7);
    // the operator sees the open link, never its code
    let open = alex.get("/api/household/enrollments").await?;
    assert_eq!(open.status, StatusCode::OK);
    assert_eq!(open.json["enrollments"][0]["display_name"], "Noa Ferrer");
    assert!(!open.json.to_string().contains(&code));
    // issuing nothing else: no login, no household until the link is redeemed
    assert_eq!(count(&env, "select count(*) from household").await?, 1);

    // the consent screen names who runs the server, never their household
    let mut anon = env.anon_at(LAN);
    let info = anon.get(&format!("/api/auth/household-enroll/{code}")).await?;
    assert_eq!(info.status, StatusCode::OK, "{:?}", info.json);
    assert_eq!(info.json["operator"], "Alex Rivera");
    assert_eq!(info.json["display_name"], "Noa Ferrer");
    assert_eq!(info.json["password_allowed"], true);
    let mut keys: Vec<&str> = info
        .json
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "display_name",
            "expires_at",
            "locale",
            "operator",
            "passkeys_possible",
            "password_allowed"
        ]
    );

    let r = anon.post("/api/auth/household-enroll/password", &noa(&code)).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.json["profile"], "noa");
    assert_eq!(r.json["recovery_codes"].as_array().map(Vec::len), Some(10));
    let noa_id = Uuid::parse_str(r.json["user_id"].as_str().unwrap_or_default())?;

    // one person, their own household, owner of their own profile and of nothing else
    let (hh, hh_name): (Uuid, String) =
        sqlx::query_as("select h.id, h.name from household h join app_user u on u.household_id = h.id where u.id = $1")
            .bind(noa_id)
            .fetch_one(env.pool())
            .await?;
    assert_ne!(hh, env.fam().household_id);
    assert_eq!(hh_name, "Ferrer");
    let grants: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select g.user_id, p.slug, g.role from profile_grant g join profile p on p.id = g.profile_id \
         where p.household_id = $1 or g.user_id = $2",
    )
    .bind(hh)
    .bind(noa_id)
    .fetch_all(env.pool())
    .await?;
    assert_eq!(grants, vec![(noa_id, "noa".to_string(), "owner".to_string())]);
    let rel: (Option<String>, Option<Uuid>, String) =
        sqlx::query_as("select relationship, user_id, country from profile where household_id = $1")
            .bind(hh)
            .fetch_one(env.pool())
            .await?;
    assert_eq!(rel, (Some("self".into()), Some(noa_id), "ES".into()));
    // the profile's data key was made with it
    let keyed: bool = sqlx::query_scalar(
        "select wrapped_dek is not null from profile_key k join profile p on p.id = k.profile_id \
         where p.household_id = $1",
    )
    .bind(hh)
    .fetch_one(env.pool())
    .await?;
    assert!(keyed);

    // the link is used up
    let mut again = env.anon_at(LAN);
    let mut body = noa(&code);
    body["display_name"] = json!("Mallory Ferrer");
    let r = again.post("/api/auth/household-enroll/password", &body).await?;
    assert_eq!((r.status, r.code()), (StatusCode::BAD_REQUEST, "enrollment_invalid"));
    assert_eq!(
        again.get(&format!("/api/auth/household-enroll/{code}")).await?.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        alex.get("/api/household/enrollments").await?.json["enrollments"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );

    // the friend's session sees their household only, and the Riveras see nothing of the friend
    let me = anon.get("/api/household").await?.json;
    assert_eq!(me["members"].as_array().map(Vec::len), Some(1));
    assert_eq!(me["profiles"].as_array().map(Vec::len), Some(1));
    let riveras = alex.get("/api/household").await?.json.to_string();
    assert!(!riveras.contains("Noa") && !riveras.contains(&noa_id.to_string()));
    let listed = alex.get("/api/profiles").await?.json.to_string();
    assert!(!listed.contains("Noa"), "{listed}");
    // only the operator issues links, and the friend is no operator of this server
    let r = anon
        .post("/api/household/enrollments", &json!({"display_name": "Somebody"}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"));
    assert_eq!(
        anon.get("/api/household/enrollments").await?.status,
        StatusCode::FORBIDDEN
    );
    Ok(())
}

#[tokio::test]
async fn only_the_operator_with_a_fresh_login_issues_links() -> R {
    let env = Env::new(true).await?;
    // Sam is a member of the first household, not its founder
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam
        .post("/api/household/enrollments", &json!({"display_name": "Noa Ferrer"}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"));
    // the operator needs step-up
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale
        .post("/api/household/enrollments", &json!({"display_name": "Noa Ferrer"}))
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    assert_eq!(
        count(
            &env,
            "select count(*) from auth_challenge where purpose = 'household_enroll'"
        )
        .await?,
        0
    );
    // bad input names the field
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/enrollments",
            &json!({"display_name": "", "locale": "xx"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let locs = r.json.to_string();
    assert!(locs.contains("display_name") && locs.contains("locale"), "{locs}");
    Ok(())
}

#[tokio::test]
async fn a_cancelled_an_expired_or_a_member_invite_code_founds_nothing() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut anon = env.anon_at(LAN);
    // cancelled
    let link = issue(&mut alex).await?;
    let id = link["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(
        alex.delete(&format!("/api/household/enrollments/{id}")).await?.status,
        StatusCode::OK
    );
    assert_eq!(
        alex.delete(&format!("/api/household/enrollments/{id}")).await?.status,
        StatusCode::NOT_FOUND
    );
    let r = anon
        .post(
            "/api/auth/household-enroll/password",
            &noa(link["code"].as_str().unwrap_or_default()),
        )
        .await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    // expired
    let link = issue(&mut alex).await?;
    sqlx::query(
        "update auth_challenge set expires_at = now() - interval '1 minute' where purpose = 'household_enroll'",
    )
    .execute(env.pool())
    .await?;
    let r = anon
        .post(
            "/api/auth/household-enroll/password",
            &noa(link["code"].as_str().unwrap_or_default()),
        )
        .await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    // a member invite joins the Riveras: it never founds a household, and a household link never
    // redeems as a member invite
    let invite = alex
        .post("/api/household/invites", &json!({"display_name": "Noa Ferrer"}))
        .await?
        .json;
    let r = anon
        .post(
            "/api/auth/household-enroll/password",
            &noa(invite["code"].as_str().unwrap_or_default()),
        )
        .await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    let link = issue(&mut alex).await?;
    let r = anon
        .post(
            "/api/auth/enroll/password",
            &json!({"code": link["code"], "password": PW}),
        )
        .await?;
    assert_eq!(r.code(), "invite_invalid", "{:?}", r.json);
    assert_eq!(count(&env, "select count(*) from household").await?, 1);
    // the operator's own login closed: the links they issued open nothing
    let code = link["code"].as_str().unwrap_or_default().to_string();
    sqlx::query("update app_user set disabled_at = now() where id = $1")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    assert_eq!(
        anon.get(&format!("/api/auth/household-enroll/{code}")).await?.status,
        StatusCode::NOT_FOUND
    );
    let r = anon.post("/api/auth/household-enroll/password", &noa(&code)).await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    assert_eq!(count(&env, "select count(*) from household").await?, 1);
    Ok(())
}

/// The household, login, profile, grant and key are made in one transaction with the link's use: a
/// failure half way leaves nothing behind and the link still works.
#[tokio::test]
async fn enrollment_is_all_or_nothing() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    let (_, code) = household::issue_household_enrollment(&mut c, env.user("alex"), "Noa Ferrer", "en").await?;
    let before = count(
        &env,
        "select (select count(*) from household) + (select count(*) from app_user) \
         + (select count(*) from profile) + (select count(*) from profile_grant) + (select count(*) from profile_key)",
    )
    .await?;
    {
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        let r = household::enroll_household(
            &mut tx,
            &code,
            &household::OwnerIn {
                display_name: "Noa Ferrer",
                locale: "en",
                sex_at_birth: Some("not-a-sex"),
                ..Default::default()
            },
            None,
        )
        .await;
        assert!(r.is_err(), "{r:?}");
        tx.rollback().await?;
    }
    let after = count(
        &env,
        "select (select count(*) from household) + (select count(*) from app_user) \
         + (select count(*) from profile) + (select count(*) from profile_grant) + (select count(*) from profile_key)",
    )
    .await?;
    assert_eq!(before, after);
    assert!(household::peek_household_enrollment(&mut c, &code).await?.is_some());
    Ok(())
}

/// A grant never joins a login to a profile of another household, whoever writes it: the database
/// refuses it, so no route can open a path from one household into the other.
#[tokio::test]
async fn a_grant_never_crosses_households() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    let (_, code) = household::issue_household_enrollment(&mut c, env.user("alex"), "Noa Ferrer", "en").await?;
    let owner = household::enroll_household(
        &mut c,
        &code,
        &household::OwnerIn {
            display_name: "Noa Ferrer",
            locale: "en",
            ..Default::default()
        },
        None,
    )
    .await?;
    for (user, profile) in [
        (owner.user_id, env.profile("alex")),
        (env.user("alex"), owner.profile_id),
    ] {
        let r = set_grant(&mut c, user, profile, "viewer", None, None, None).await;
        let msg = format!("{r:?}");
        assert!(r.is_err() && msg.contains("profile_grant_same_household"), "{msg}");
    }
    // nor over REST: the friend cannot name a Rivera login
    let mut noa = env.as_user(owner.user_id).await?;
    let r = noa
        .put(
            "/api/grants",
            &json!({"user_id": env.user("alex"), "profile": "noa", "role": "viewer"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    Ok(())
}

/// The friend manages their own access: an agent token for their own profile only, and closing their
/// account leaves no name of theirs on the server.
#[tokio::test]
async fn the_friend_issues_their_own_agent_token_and_can_leave() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    let (_, code) = household::issue_household_enrollment(&mut c, env.user("alex"), "Noa Ferrer", "en").await?;
    let owner = household::enroll_household(
        &mut c,
        &code,
        &household::OwnerIn {
            display_name: "Noa Ferrer",
            locale: "en",
            ..Default::default()
        },
        None,
    )
    .await?;
    let mut noa = env.as_user(owner.user_id).await?;
    let r = noa
        .post(
            "/api/tokens",
            &json!({"label": "Noa's agent", "profiles": ["noa"], "scopes": ["read:summary", "read:labs"], "days": 30}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    for other in [env.profile("alex").to_string(), "alex".to_string()] {
        let r = noa
            .post(
                "/api/tokens",
                &json!({"label": "x", "profiles": [other], "scopes": ["read:summary"], "days": 30}),
            )
            .await?;
        assert!(r.status.is_client_error(), "{other}: {:?}", r.json);
    }
    // the Riveras never see the friend's token
    let mut alex = env.as_user(env.user("alex")).await?;
    assert!(!alex.get("/api/tokens").await?.json.to_string().contains("Noa"));

    let r = noa
        .delete("/api/account?confirm=Noa%20Ferrer&delete_profile=true")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let name: String = sqlx::query_scalar("select name from household where id = $1")
        .bind(owner.household_id)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(name, "Closed household");
    // the operator's household keeps its name
    let rivera: String = sqlx::query_scalar("select name from household where id = $1")
        .bind(env.fam().household_id)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(rivera, "Rivera");
    Ok(())
}

/// The passkey path: the passkey is made for this link's form and finishes only with the same link.
#[tokio::test]
async fn a_passkey_founds_the_household_with_the_same_link_only() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let first = issue(&mut alex).await?;
    let second = issue(&mut alex).await?;
    let mut anon = env.anon();
    let mut key = SoftKey::default();
    let form = |code: &Value| json!({"code": code, "display_name": "Noa Ferrer", "locale": "en", "country": "ES"});
    let opts = anon
        .post("/api/auth/household-enroll/begin", &form(&first["code"]))
        .await?;
    assert_eq!(opts.status, StatusCode::OK, "{:?}", opts.json);
    let credential = key.create(&opts.json, None);
    // finished with the other link: refused, and neither link is used
    let r = anon
        .post(
            "/api/auth/household-enroll/finish",
            &json!({"code": second["code"], "credential": credential}),
        )
        .await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    // nor at the member-invite finish
    let opts = anon
        .post("/api/auth/household-enroll/begin", &form(&first["code"]))
        .await?;
    let credential = key.create(&opts.json, None);
    let r = anon
        .post(
            "/api/auth/enroll/finish",
            &json!({"code": first["code"], "credential": credential}),
        )
        .await?;
    assert_eq!(r.code(), "invite_invalid", "{:?}", r.json);
    let opts = anon
        .post("/api/auth/household-enroll/begin", &form(&first["code"]))
        .await?;
    let credential = key.create(&opts.json, None);
    let r = anon
        .post(
            "/api/auth/household-enroll/finish",
            &json!({"code": first["code"], "credential": credential, "label": "phone"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.json["profile"], "noa");
    let state = anon.get("/api/auth/state").await?.json;
    assert_eq!(state["user"]["display_name"], "Noa Ferrer");
    assert_eq!(state["user"]["passkeys"], 1);
    assert_eq!(count(&env, "select count(*) from household").await?, 2);
    // the second link is still open
    assert_eq!(
        alex.get("/api/household/enrollments").await?.json["enrollments"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}
