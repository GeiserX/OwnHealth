//! An independent household on the same server: the instance operator issues a single-use link, the
//! person who opens it founds a household of their own (login, own profile as owner, its data key), and
//! neither household can reach the other. The operator role belongs to one login, never to a profile.
//! The full route and tool walk is `crates/ownhealth/tests/household_isolation.rs`. Synthetic people
//! only.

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

/// Alex (who set up the server, so its operator) issues a link for Noa.
async fn issue(client: &mut Client) -> anyhow::Result<Value> {
    let r = client
        .post(
            "/api/instance/enrollments",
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

/// Make `to` an owner of every profile of the household, so `from` can close their login without
/// leaving a profile nobody reaches.
async fn hand_over(env: &Env, to: Uuid) -> R {
    let profiles: Vec<Uuid> = sqlx::query_scalar("select id from profile where household_id = $1")
        .bind(env.fam().household_id)
        .fetch_all(env.pool())
        .await?;
    let mut c = env.pool().acquire().await?;
    for profile in profiles {
        set_grant(&mut c, to, profile, "owner", None, None, None).await?;
    }
    Ok(())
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
            .ends_with(&format!("/join#code={code}"))
    );
    assert_eq!(link["expires_in_days"], 7);
    // the operator sees the open link, never its code
    let open = alex.get("/api/instance/enrollments").await?;
    assert_eq!(open.status, StatusCode::OK);
    assert_eq!(open.json["enrollments"][0]["display_name"], "Noa Ferrer");
    assert!(!open.json.to_string().contains(&code));
    // issuing nothing else: no login, no household until the link is redeemed
    assert_eq!(count(&env, "select count(*) from household").await?, 1);

    // the consent screen names who runs the server, never their household
    let mut anon = env.anon_at(LAN);
    let info = anon
        .post("/api/auth/household-enroll/info", &json!({"code": code}))
        .await?;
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
    // the sign-in name carries the household's tag, so no other household's names ever matter
    let tag: String = sqlx::query_scalar(
        "select h.login_tag from household h join app_user u on u.household_id = h.id \
         where u.id = $1",
    )
    .bind(noa_id)
    .fetch_one(env.pool())
    .await?;
    assert_eq!(r.json["login_name"], format!("noa ferrer@{tag}"));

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
    assert_eq!((r.status, r.code()), (StatusCode::NOT_FOUND, "enrollment_invalid"));
    assert_eq!(
        again
            .post("/api/auth/household-enroll/info", &json!({"code": code}))
            .await?
            .status,
        StatusCode::NOT_FOUND
    );
    assert!(
        alex.get("/api/instance/enrollments").await?.json["enrollments"]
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
        .post("/api/instance/enrollments", &json!({"display_name": "Somebody"}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "operator_only"));
    for path in ["/api/instance/enrollments", "/api/instance", "/api/audit/chain"] {
        let r = anon.get(path).await?;
        assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "operator_only"), "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn only_the_operator_with_a_fresh_login_issues_links() -> R {
    let env = Env::new(true).await?;
    // Sam owns a profile of the first household but does not run the server
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam
        .post("/api/instance/enrollments", &json!({"display_name": "Noa Ferrer"}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "operator_only"));
    // the operator needs step-up
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale
        .post("/api/instance/enrollments", &json!({"display_name": "Noa Ferrer"}))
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
            "/api/instance/enrollments",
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
        alex.delete(&format!("/api/instance/enrollments/{id}")).await?.status,
        StatusCode::OK
    );
    assert_eq!(
        alex.delete(&format!("/api/instance/enrollments/{id}")).await?.status,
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
    // the operator's own login closed: the links they issued are gone and the role with them
    let code = link["code"].as_str().unwrap_or_default().to_string();
    hand_over(&env, env.user("sam")).await?;
    {
        let mut tx = env.pool().begin().await?;
        household::delete_account(&mut tx, env.user("alex")).await?;
        tx.commit().await?;
    }
    assert_eq!(
        anon.post("/api/auth/household-enroll/info", &json!({"code": code}))
            .await?
            .status,
        StatusCode::NOT_FOUND
    );
    let r = anon.post("/api/auth/household-enroll/password", &noa(&code)).await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    assert_eq!(count(&env, "select count(*) from household").await?, 1);
    assert_eq!(
        count(
            &env,
            "select count(*) from auth_challenge where purpose = 'household_enroll' and used_at is null"
        )
        .await?,
        0
    );
    assert_eq!(
        count(
            &env,
            "select count(*) from instance_authority where operator_user_id is not null"
        )
        .await?,
        0
    );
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

    // an invite whose link ran out keeps no household open, even once the expired challenges are swept
    let r = noa
        .post("/api/household/invites", &json!({"display_name": "Ivo Serra"}))
        .await?;
    assert!(r.status.is_success(), "{:?}", r.json);
    let ivo: Uuid =
        sqlx::query_scalar("select id from app_user where household_id = $1 and display_name = 'Ivo Serra'")
            .bind(owner.household_id)
            .fetch_one(env.pool())
            .await?;
    sqlx::query("update auth_challenge set expires_at = now() - interval '2 days' where user_id = $1")
        .bind(ivo)
        .execute(env.pool())
        .await?;
    // the next challenge issued sweeps the expired ones
    ownhealth_auth::challenges::issue(&mut c, "login", b"walk sweep", Default::default()).await?;
    let kept: i64 = sqlx::query_scalar("select count(*) from auth_challenge where user_id = $1")
        .bind(ivo)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(kept, 1, "the swept challenges keep the invite");
    let r = noa
        .delete("/api/account?confirm=Noa%20Ferrer&delete_profile=true")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let name: String = sqlx::query_scalar("select name from household where id = $1")
        .bind(owner.household_id)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(name, "Closed household");
    let closed: bool = sqlx::query_scalar("select disabled_at is not null from app_user where id = $1")
        .bind(ivo)
        .fetch_one(env.pool())
        .await?;
    assert!(closed, "the invitee's login closes with the household");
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
    assert_eq!(state["user"]["operator"], false);
    assert_eq!(count(&env, "select count(*) from household").await?, 2);
    // the second link is still open
    assert_eq!(
        alex.get("/api/instance/enrollments").await?.json["enrollments"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

/// The role belongs to one login: a profile changing hands never moves it, it passes on only through
/// the operator's own stepped-up action (or the host command), and it ends with the login.
#[tokio::test]
async fn the_operator_role_stays_with_its_login() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(alex.get("/api/auth/state").await?.json["user"]["operator"], true);
    let link = issue(&mut alex).await?;
    // handing it on needs a fresh login, and only to a login of the operator's own household
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale
        .put("/api/instance/operator", &json!({"user_id": env.user("sam")}))
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    let mut c = env.pool().acquire().await?;
    let (_, code) = household::issue_household_enrollment(&mut c, env.user("alex"), "Noa Ferrer", "en").await?;
    let noa = household::enroll_household(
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
    let r = alex
        .put("/api/instance/operator", &json!({"user_id": noa.user_id}))
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::NOT_FOUND, "unknown_user"),
        "{:?}",
        r.json
    );
    let r = alex
        .put("/api/instance/operator", &json!({"user_id": env.user("sam")}))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    // Sam runs it now; Alex's links ended with Alex's role
    assert_eq!(alex.get("/api/instance").await?.code(), "operator_only");
    let mut anon = env.anon_at(LAN);
    let r = anon
        .post("/api/auth/household-enroll/password", &noa_form(&link))
        .await?;
    assert_eq!(r.code(), "enrollment_invalid", "{:?}", r.json);
    let mut sam = env.as_user(env.user("sam")).await?;
    assert_eq!(sam.get("/api/instance").await?.status, StatusCode::OK);

    // Sam closes the account, and a new login claims Sam's profile: it runs nothing
    hand_over(&env, env.user("alex")).await?;
    // Alex keeps a passkey, so the household still has a usable login and stays open
    sqlx::query("insert into passkey (id, user_id, public_key) values ($1, $2, $3)")
        .bind(&b"alex-key"[..])
        .bind(env.user("alex"))
        .bind(&b"walk"[..])
        .execute(env.pool())
        .await?;
    {
        let mut tx = env.pool().begin().await?;
        household::delete_account(&mut tx, env.user("sam")).await?;
        tx.commit().await?;
    }
    let claimant: Uuid = sqlx::query_scalar(
        "insert into app_user (household_id, display_name, locale) values ($1, 'Sam Rivera', 'en') returning id",
    )
    .bind(env.fam().household_id)
    .fetch_one(env.pool())
    .await?;
    sqlx::query("update profile set user_id = $1 where id = $2")
        .bind(claimant)
        .bind(env.profile("sam"))
        .execute(env.pool())
        .await?;
    let mut new = env.as_user(claimant).await?;
    assert_eq!(new.get("/api/instance").await?.code(), "operator_only");
    assert_eq!(new.get("/api/auth/state").await?.json["user"]["operator"], false);
    // nobody runs it until the host names someone
    assert!(household::instance_operator(&mut c).await?.is_none());
    ownhealth_core::instance::assign_operator(&mut c, env.user("alex")).await?;
    assert_eq!(alex.get("/api/instance").await?.status, StatusCode::OK);
    Ok(())
}

fn noa_form(link: &Value) -> Value {
    noa(link["code"].as_str().unwrap_or_default())
}

/// Sign-in names are set once, never follow a rename, and two households never compete for one.
#[tokio::test]
async fn a_sign_in_name_is_the_households_own() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut tags = Vec::new();
    for _ in 0..2 {
        let link = issue(&mut alex).await?;
        let mut anon = env.anon_at(LAN);
        let r = anon
            .post("/api/auth/household-enroll/password", &noa_form(&link))
            .await?;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
        tags.push(r.json["login_name"].as_str().unwrap_or_default().to_string());
    }
    // two people called Noa Ferrer, in two households: two names, and both sign in
    assert_ne!(tags[0], tags[1]);
    for name in &tags {
        let mut anon = env.anon_at(LAN);
        let r = anon
            .post("/api/auth/password/login", &json!({"name": name, "password": PW}))
            .await?;
        assert_eq!(r.status, StatusCode::OK, "{name}: {:?}", r.json);
    }
    // a rename leaves the sign-in name alone
    sqlx::query("update app_user set display_name = 'Alex Rivera' where login_name = $1")
        .bind(&tags[0])
        .execute(env.pool())
        .await?;
    let mut anon = env.anon_at(LAN);
    let r = anon
        .post("/api/auth/password/login", &json!({"name": tags[0], "password": PW}))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    // the bare name is nobody's, and says so the same way a wrong password does
    let bare = anon
        .post(
            "/api/auth/password/login",
            &json!({"name": "noa ferrer", "password": PW}),
        )
        .await?;
    let wrong = anon
        .post(
            "/api/auth/password/login",
            &json!({"name": tags[0], "password": "not it at all"}),
        )
        .await?;
    assert_eq!((bare.status, bare.json.clone()), (wrong.status, wrong.json));
    // the database keeps names unique
    let r = sqlx::query("update app_user set login_name = $1 where login_name = $2")
        .bind(&tags[0])
        .bind(&tags[1])
        .execute(env.pool())
        .await;
    assert!(format!("{r:?}").contains("app_user_login_name"), "{r:?}");
    Ok(())
}

/// A link with no live code answers the same, whatever name the form carries: no name is ever
/// looked up before the link is.
#[tokio::test]
async fn a_dead_link_tells_nothing_about_names() -> R {
    let env = Env::new(true).await?;
    let mut anon = env.anon_at(LAN);
    let mut answers = Vec::new();
    for name in ["Alex Rivera", "Nobody Here"] {
        let mut body = noa("not-a-live-code-at-all-000000");
        body["display_name"] = json!(name);
        let r = anon.post("/api/auth/household-enroll/password", &body).await?;
        answers.push((r.status, r.json));
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0].0, StatusCode::NOT_FOUND);
    Ok(())
}

/// Passwords only at a local address over plain http: a public http address refuses them, on every
/// password route and in what the screens are told.
#[tokio::test]
async fn passwords_stay_on_the_local_network() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let link = issue(&mut alex).await?;
    let mut public = env.anon_at("http://health.example.com");
    let info = public
        .post("/api/auth/household-enroll/info", &json!({"code": link["code"]}))
        .await?;
    assert_eq!(info.json["password_allowed"], false, "{:?}", info.json);
    assert_eq!(public.get("/api/auth/state").await?.json["password_allowed"], false);
    let r = public
        .post("/api/auth/household-enroll/password", &noa_form(&link))
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "password_not_here"),
        "{:?}",
        r.json
    );
    let r = public
        .post(
            "/api/auth/password/login",
            &json!({"name": "alex rivera", "password": PW}),
        )
        .await?;
    assert_eq!(r.code(), "password_not_here");
    // the link is still open, and works from the local address
    let mut lan = env.anon_at(LAN);
    let r = lan
        .post("/api/auth/household-enroll/password", &noa_form(&link))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    Ok(())
}
