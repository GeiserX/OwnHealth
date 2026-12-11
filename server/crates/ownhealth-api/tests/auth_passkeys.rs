//! First-run setup, passkey login, recovery codes, step-up and the password fallback, through the
//! REST API (`tests/security/test_passkeys.py`, `test_password.py`).

#[path = "auth_support.rs"]
mod support;

use axum::http::StatusCode;
use ownhealth_auth::passkeys::{self, Rp};
use ownhealth_auth::testing::SoftKey;
use serde_json::{Value, json};
use support::{BASE, Client, Env, LAN};

type R = anyhow::Result<()>;

async fn setup_owner(client: &mut Client, key: &mut SoftKey) -> anyhow::Result<Value> {
    let opts = client
        .post(
            "/api/auth/setup/begin",
            &json!({"household_name": "Rivera", "display_name": "Alex Rivera"}),
        )
        .await?
        .json;
    assert_eq!(opts["authenticatorSelection"]["residentKey"], "required");
    // Only key types the server verifies: 1.0.5 offered EdDSA (-8) first, and an authenticator that
    // took it could never finish (passkeys.rs `algorithms`).
    let offered: Vec<i64> = opts["pubKeyCredParams"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["alg"].as_i64()).collect())
        .unwrap_or_default();
    assert_eq!(offered, vec![-7, -35, -257], "{opts}");
    let r = client
        .post(
            "/api/auth/setup/finish",
            &json!({"credential": key.create(&opts, None), "label": "laptop"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    Ok(r.json)
}

#[tokio::test]
async fn first_run_setup_then_login() -> R {
    let env = Env::new(false).await?;
    let mut anon = env.anon();
    assert_eq!(anon.get("/api/auth/state").await?.json["setup_needed"], true);
    let mut key = SoftKey::default();
    let out = setup_owner(&mut anon, &mut key).await?;
    assert_eq!(out["profile"], "alex");
    assert_eq!(out["recovery_codes"].as_array().map(Vec::len), Some(10));
    // the setup response set the session cookie
    let state = anon.get("/api/auth/state").await?.json;
    assert_eq!(state["user"]["display_name"], "Alex Rivera");
    assert_eq!(
        (
            &state["setup_needed"],
            &state["user"]["passkeys"],
            &state["step_up_fresh"]
        ),
        (&json!(false), &json!(1), &json!(true))
    );
    let grants: Vec<(String, String)> =
        sqlx::query_as("select p.slug, g.role from profile_grant g join profile p on p.id = g.profile_id")
            .fetch_all(env.pool())
            .await?;
    assert_eq!(grants, vec![("alex".to_string(), "owner".to_string())]);

    // a second setup is refused: the instance has an owner
    let mut again = env.anon();
    let r = again
        .post("/api/auth/setup/begin", &json!({"display_name": "Mallory"}))
        .await?;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // log out, then log back in with the passkey
    let r = anon.post0("/api/auth/logout").await?;
    assert_eq!(r.json, json!({"ok": true}));
    assert!(r.set_cookies()[0].starts_with("oh_session=\"\"; expires="));
    assert_eq!(anon.me().await?, Value::Null);
    let opts = anon.post0("/api/auth/login/begin").await?.json;
    let assertion = key.get(&opts, None, None);
    let r = anon
        .post("/api/auth/login/finish", &json!({"credential": assertion}))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(anon.me().await?["display_name"], "Alex Rivera");
    // the same assertion again, or a new signature over the same challenge: the challenge is used up
    let mut again = env.anon();
    let r = again
        .post("/api/auth/login/finish", &json!({"credential": assertion}))
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let resigned = key.get(&opts, None, None); // higher sign count
    let r = again
        .post("/api/auth/login/finish", &json!({"credential": resigned}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::UNAUTHORIZED, "challenge_invalid"));
    // the re-signed attempt was refused
    assert_eq!(
        env.scalar_i64("select sign_count from passkey").await?,
        i64::from(key.count - 1)
    );
    assert_eq!(
        env.scalar_i64("select count(*) from audit_event where action = 'login'")
            .await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn login_rejects_wrong_origin_and_unknown_key() -> R {
    let env = Env::new(false).await?;
    let mut key = SoftKey::default();
    setup_owner(&mut env.anon(), &mut key).await?;
    let mut c = env.anon();
    let opts = c.post0("/api/auth/login/begin").await?.json;
    let bad_origin = key.get(&opts, Some("https://evil.example"), None);
    let r = c
        .post("/api/auth/login/finish", &json!({"credential": bad_origin}))
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let mut stranger = SoftKey {
        user_handle: Some(vec![b'x'; 16]),
        ..Default::default()
    };
    let opts = c.post0("/api/auth/login/begin").await?.json;
    let r = c
        .post(
            "/api/auth/login/finish",
            &json!({"credential": stranger.get(&opts, None, None)}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::UNAUTHORIZED, "passkey_unknown"));
    let opts = c.post0("/api/auth/login/begin").await?.json;
    let mut forged = key.get(&opts, None, None);
    let sig = forged["response"]["signature"].as_str().unwrap_or_default().to_string();
    forged["response"]["signature"] = json!(format!("{}AAAA", &sig[..sig.len() - 4]));
    let r = c.post("/api/auth/login/finish", &json!({"credential": forged})).await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // the wrong RP id
    let opts = c.post0("/api/auth/login/begin").await?.json;
    let other_rp = key.get(&opts, None, Some("evil.example"));
    let r = c
        .post("/api/auth/login/finish", &json!({"credential": other_rp}))
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(c.me().await?, Value::Null);
    Ok(())
}

#[tokio::test]
async fn recovery_code_logs_in_once_without_step_up() -> R {
    let env = Env::new(false).await?;
    let mut key = SoftKey::default();
    let out = setup_owner(&mut env.anon(), &mut key).await?;
    let codes: Vec<String> = serde_json::from_value(out["recovery_codes"].clone())?;
    let mut c = env.anon();
    let r = c.post("/api/auth/recovery", &json!({"code": "0000-0000-0000"})).await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // case and dashes do not matter
    let r = c
        .post("/api/auth/recovery", &json!({"code": codes[3].to_lowercase()}))
        .await?;
    assert_eq!((r.status, &r.json["recovery_codes_left"]), (StatusCode::OK, &json!(9)));
    let state = c.get("/api/auth/state").await?.json;
    assert_eq!(
        (&state["method"], &state["step_up_fresh"]),
        (&json!("recovery"), &json!(false))
    );
    // step-up-gated: creating a token
    let body = json!({"label": "x", "profiles": ["alex"]});
    assert_eq!(c.post("/api/tokens", &body).await?.code(), "step_up_required");
    // the code is used up
    let r = env
        .anon()
        .post("/api/auth/recovery", &json!({"code": codes[3]}))
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // after a recovery login the person adds a new passkey, and step-up works with it
    let mut new_key = SoftKey::default();
    let opts = c.post0("/api/auth/passkeys/begin").await?.json;
    assert_eq!(opts["excludeCredentials"].as_array().map(Vec::len), Some(1));
    let r = c
        .post(
            "/api/auth/passkeys/finish",
            &json!({"credential": new_key.create(&opts, None)}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let begin = c.post0("/api/auth/step-up/begin").await?.json;
    assert_eq!(begin["method"], "passkey");
    let r = c
        .post(
            "/api/auth/step-up/finish",
            &json!({"credential": new_key.get(&begin["options"], None, None)}),
        )
        .await?;
    assert_eq!(r.json["ok"], true, "{:?}", r.json);
    assert_eq!(c.post("/api/tokens", &body).await?.status, StatusCode::CREATED);
    Ok(())
}

#[tokio::test]
async fn step_up_rejects_another_users_passkey() -> R {
    let env = Env::new(false).await?;
    let mut key = SoftKey::default();
    setup_owner(&mut env.anon(), &mut key).await?;
    let (hh, alex): (uuid::Uuid, uuid::Uuid) = sqlx::query_as("select household_id, id from app_user")
        .fetch_one(env.pool())
        .await?;
    let sam: uuid::Uuid =
        sqlx::query_scalar("insert into app_user (household_id, display_name) values ($1, 'Sam Rivera') returning id")
            .bind(hh)
            .fetch_one(env.pool())
            .await?;
    // added from a fresh session (adding a passkey needs one), then used from a stale one
    let mut sam_key = SoftKey::default();
    let mut sam_fresh = env.as_user(sam).await?;
    let opts = sam_fresh.post0("/api/auth/passkeys/begin").await?.json;
    let r = sam_fresh
        .post(
            "/api/auth/passkeys/finish",
            &json!({"credential": sam_key.create(&opts, None)}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK);
    let mut sam_client = env.stale(sam).await?;
    let begin = sam_client.post0("/api/auth/step-up/begin").await?.json;
    // Alex's key answering Sam's step-up challenge: refused, and the session stays not fresh
    let r = sam_client
        .post(
            "/api/auth/step-up/finish",
            &json!({"credential": key.get(&begin["options"], None, None)}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(!sam_client.step_up_fresh().await?);
    // Sam's own challenge and passkey, handed to Alex's stale session: refused too
    let mut alex_client = env.stale(alex).await?;
    let begin = sam_client.post0("/api/auth/step-up/begin").await?.json;
    let r = alex_client
        .post(
            "/api/auth/step-up/finish",
            &json!({"credential": sam_key.get(&begin["options"], None, None)}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(!alex_client.step_up_fresh().await?);

    // finish_login itself refuses a step-up challenge answered with another user's passkey
    let rp = Rp::from_base_url(BASE);
    let mut tx = env.pool().begin().await?;
    let opts = passkeys::begin_login(&mut tx, &rp, Some(sam), None).await?;
    let res = passkeys::finish_login(&mut tx, &key.get(&opts, None, None), &rp, "step_up").await;
    assert!(res.is_err(), "a step-up challenge for Sam is never answered by Alex");
    let _ = alex;
    Ok(())
}

#[tokio::test]
async fn adding_a_passkey_needs_a_fresh_login() -> R {
    let env = Env::new(true).await?;
    let alex = env.user("alex");
    // a session without a fresh login cannot plant a passkey it could later step up with
    let r = env.stale(alex).await?.post0("/api/auth/passkeys/begin").await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));
    let r = env.as_user(alex).await?.post0("/api/auth/passkeys/begin").await?;
    assert_eq!(r.status, StatusCode::OK);
    // a recovery-code login may add one right after it logs in, not for the rest of the session
    let mut recovered = env.login(alex, false, "recovery").await?;
    assert_eq!(
        recovered.post0("/api/auth/passkeys/begin").await?.status,
        StatusCode::OK
    );
    sqlx::query(
        "update user_session set created_at = now() - interval '6 minutes' where user_id = $1 and method = 'recovery'",
    )
    .bind(alex)
    .execute(env.pool())
    .await?;
    let r = recovered.post0("/api/auth/passkeys/begin").await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));
    Ok(())
}

#[tokio::test]
async fn removing_the_last_way_in_is_refused() -> R {
    let env = Env::new(false).await?;
    let mut key = SoftKey::default();
    let mut owner = env.anon();
    setup_owner(&mut owner, &mut key).await?;
    let listed = owner.get("/api/auth/passkeys").await?.json;
    let id = listed["items"][0]["id"].as_str().unwrap_or_default().to_string();
    let r = owner.delete(&format!("/api/auth/passkeys/{id}")).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "last_passkey"));
    let codes = owner.post0("/api/auth/recovery-codes").await?.json;
    assert_eq!(codes["recovery_codes"].as_array().map(Vec::len), Some(10));
    Ok(())
}

#[tokio::test]
async fn lan_install_uses_password() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon_at(LAN);
    let state = c.get("/api/auth/state").await?.json;
    assert_eq!(
        (&state["passkeys_possible"], &state["password_allowed"]),
        (&json!(false), &json!(true))
    );
    let r = c
        .post("/api/auth/setup/begin", &json!({"display_name": "Alex Rivera"}))
        .await?;
    assert_eq!(r.code(), "passkeys_unavailable");
    let r = c
        .post(
            "/api/auth/setup/password",
            &json!({"display_name": "Alex Rivera", "password": "short"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json["detail"][0]["loc"], json!(["body", "password"]));
    let r = c
        .post(
            "/api/auth/setup/password",
            &json!({"display_name": "Alex Rivera", "password": "a long synthetic pass", "country": "X1"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::UNPROCESSABLE_ENTITY, "bad_input"));
    let r = c
        .post(
            "/api/auth/setup/password",
            &json!({"display_name": "Alex Rivera", "password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    // plain HTTP: a Secure cookie would never come back
    let cookie = r.set_cookies().join("\n");
    assert!(cookie.starts_with("oh_session=") && !cookie.to_lowercase().contains("secure"));
    assert!(
        cookie.ends_with("; HttpOnly; Max-Age=43200; Path=/; SameSite=lax"),
        "{cookie}"
    );
    assert_eq!(c.me().await?["display_name"], "Alex Rivera");

    let mut other = env.anon_at(LAN);
    let r = other
        .post(
            "/api/auth/password/login",
            &json!({"name": "alex rivera", "password": "wrong one"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = other
        .post(
            "/api/auth/password/login",
            &json!({"name": "Alex Rivera", "password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK);
    // step-up with the password
    assert_eq!(
        other.post0("/api/auth/step-up/begin").await?.json,
        json!({"method": "password"})
    );
    let r = other
        .post("/api/auth/step-up/finish", &json!({"password": "nope"}))
        .await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = other
        .post(
            "/api/auth/step-up/finish",
            &json!({"password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!(r.json["ok"], true);

    // behind HTTPS the same instance refuses passwords: passkeys work there
    let r = env
        .anon()
        .post(
            "/api/auth/password/login",
            &json!({"name": "Alex Rivera", "password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "passkeys_available"));
    Ok(())
}

#[tokio::test]
async fn bodies_are_validated_like_fastapi() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon();
    let r = c.post0("/api/auth/setup/begin").await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json["detail"][0]["type"], "missing");
    let r = c
        .post("/api/auth/setup/begin", &json!({"household_name": "Rivera"}))
        .await?;
    assert_eq!(r.json["detail"][0]["loc"], json!(["body", "display_name"]));
    let r = c.post("/api/auth/setup/begin", &json!({"display_name": ""})).await?;
    assert_eq!(
        r.json["detail"][0],
        json!({"type": "string_too_short", "loc": ["body", "display_name"],
               "msg": "String should have at least 1 character", "input": "", "ctx": {"min_length": 1}})
    );
    Ok(())
}

/// A 422 never repeats a secret field (passcode, password, pin, secret, token), on any route: not
/// in `input`, not in `msg`. The other fields still come back.
#[tokio::test]
async fn a_422_never_repeats_a_password() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon_at(LAN);
    let secret = "SECRET-login-5521";
    for body in [
        json!({"name": 7, "password": secret}),
        json!({"password": secret}),
        json!({"name": "Alex Rivera", "password": secret, "nested": {"api_token": secret}, "extra": [{"pin": secret}]}),
    ] {
        let r = c.post("/api/auth/password/login", &body).await?;
        if r.status == StatusCode::UNPROCESSABLE_ENTITY {
            assert!(!r.json.to_string().contains(secret), "{body}: {:?}", r.json);
        }
    }
    let r = c
        .post("/api/auth/password/login", &json!({"name": 7, "password": secret}))
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert_eq!(
        r.json["detail"][0]["input"]["name"], 7,
        "the rest still comes back: {:?}",
        r.json
    );
    // a password of the wrong type: serde names the value in its message
    let r = c
        .post(
            "/api/auth/password/login",
            &json!({"name": "Alex Rivera", "password": 55_214_455}), // ggignore: synthetic test value
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains("55214455"), "{:?}", r.json);
    // a field check of the handler (too long) on the password
    let long = format!("SECRET-{}", "x".repeat(300));
    let r = c
        .post(
            "/api/auth/password/login",
            &json!({"name": "Alex Rivera", "password": long}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains("SECRET-"), "{:?}", r.json);
    // first run with a password
    let r = c
        .post(
            "/api/auth/setup/password",
            &json!({"display_name": 5, "password": secret}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains(secret), "{:?}", r.json);
    Ok(())
}

/// A recovery code or an invite code is a way in, so a 4xx never repeats it, as it never repeats a
/// password: not on the recovery route, not on the three enroll routes, not in `input` and not in
/// `msg`. The codes here are made up; the rule does not depend on a code being valid.
#[tokio::test]
async fn a_422_never_repeats_a_recovery_or_an_invite_code() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon_at(LAN);
    let code = "test-code-aaaa-bbbb-cccc";
    let three = format!("{code} {code} {code}");
    let long = format!("{code}-{}", "z".repeat(80));
    for (path, body) in [
        // three codes pasted at once: too long for one
        ("/api/auth/recovery", json!({"code": three})),
        ("/api/auth/recovery", json!({"code": [code]})),
        ("/api/auth/recovery", json!({"code": {"value": code}})),
        ("/api/auth/enroll/begin", json!({"code": [code]})),
        ("/api/auth/enroll/begin", json!({"code": long})),
        // no credential: serde names the missing field and the whole body comes back as input
        ("/api/auth/enroll/finish", json!({"code": code})),
        ("/api/auth/enroll/finish", json!({"code": long, "credential": {}})),
        (
            "/api/auth/enroll/password",
            json!({"code": long, "password": "a long synthetic pass"}),
        ),
        (
            "/api/auth/enroll/password",
            json!({"code": [code], "password": "a long synthetic pass"}),
        ),
    ] {
        let r = c.post(path, &body).await?;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {body}: {:?}",
            r.json
        );
        assert!(!r.json.to_string().contains(code), "{path} {body}: {:?}", r.json);
    }
    // the redaction is as narrow as the secret: the other fields of the body still come back
    let r = c
        .post("/api/auth/enroll/finish", &json!({"code": code, "label": "laptop"}))
        .await?;
    assert_eq!(r.json["detail"][0]["input"]["label"], "laptop", "{:?}", r.json);
    Ok(())
}

/// A secret field is found whatever its letter case and separators: `passCode`, `pass_word`,
/// `Pass-Code`, `recovery-code` and `invite_code` are never repeated, on any route.
#[tokio::test]
async fn a_422_hides_a_secret_field_in_any_spelling() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon_at(LAN);
    let secret = "test-value-dddd-eeee";
    let mut body = json!({"name": 7});
    for field in [
        "passCode",
        "passWord",
        "pass_code",
        "pass_word",
        "Pass-Code",
        "recovery-code",
        "recoveryCode",
        "invite_code",
        "InviteCode",
        "enroll_code",
    ] {
        body[field] = json!(secret);
    }
    let r = c.post("/api/auth/password/login", &body).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
    assert!(!r.json.to_string().contains(secret), "{:?}", r.json);
    assert_eq!(r.json["detail"][0]["input"], json!({"name": 7}), "{:?}", r.json);
    Ok(())
}

/// A body that is not a JSON object is never sent back: it may be a password or a code typed alone.
#[tokio::test]
async fn a_422_never_repeats_a_body_that_is_not_an_object() -> R {
    let env = Env::new(false).await?;
    let mut c = env.anon_at(LAN);
    let secret = "test-value-ffff-gggg";
    for body in [json!(secret), json!([secret]), json!([{"password": secret}])] {
        let r = c.post("/api/auth/password/login", &body).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json);
        assert!(!r.json.to_string().contains(secret), "{:?}", r.json);
    }
    Ok(())
}
