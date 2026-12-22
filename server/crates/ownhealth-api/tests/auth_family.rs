//! Household roles, relatives without a login, invites and claiming, locks, switches, the audit
//! viewer (`tests/security/test_family.py`).

#[path = "auth_support.rs"]
mod support;

use std::collections::BTreeSet;

use axum::http::StatusCode;
use ownhealth_auth::household;
use ownhealth_auth::testing::SoftKey;
use ownhealth_core::access::{
    Principal, ProfileLock, accessible_profiles, create_user, effective_permission, lock_profile, set_grant,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use serde_json::{Value, json};
use support::{Env, LAN};
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn perm(env: &Env, user: Uuid, profile: Uuid) -> anyhow::Result<ownhealth_core::access::Permission> {
    let mut c = env.pool().acquire().await?;
    let hh: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(user)
        .fetch_one(&mut *c)
        .await?;
    Ok(effective_permission(&mut c, &Principal::session(user, hh), profile).await?)
}

#[tokio::test]
async fn household_view_is_scoped() -> R {
    let env = Env::new(true).await?;
    let alex = env.as_user(env.user("alex")).await?.get("/api/household").await?.json;
    let names: BTreeSet<&str> = alex["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["display_name"].as_str())
        .collect();
    assert_eq!(names, BTreeSet::from(["Alex Rivera", "Sam Rivera"]));
    let by_slug = |slug: &str| -> Value {
        alex["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["slug"] == slug)
            .cloned()
            .unwrap_or(Value::Null)
    };
    // guardian of an unclaimed profile manages it; a caregiver and a viewer do not
    assert_eq!(by_slug("alex")["can_manage"], true);
    assert_eq!(by_slug("lucia")["can_manage"], true);
    assert_eq!(by_slug("carmen")["can_manage"], false);
    assert_eq!(by_slug("sam")["can_manage"], false);
    // the caller first, then partner, children, parents
    assert_eq!(alex["profiles"][0]["slug"], "alex");
    assert_eq!(alex["profiles"][0]["is_self"], true);
    // Alex sees all grants on profiles he manages, plus his own; not Sam's grant on sam
    let seen: BTreeSet<(String, String, String)> = alex["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| {
            (
                g["user_id"].as_str().unwrap_or_default().to_string(),
                g["profile"].as_str().unwrap_or_default().to_string(),
                g["role"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let (a, s) = (env.user("alex").to_string(), env.user("sam").to_string());
    assert!(seen.contains(&(s.clone(), "alex".into(), "viewer".into())));
    assert!(seen.contains(&(a, "sam".into(), "viewer".into())));
    assert!(!seen.contains(&(s, "sam".into(), "owner".into())));
    Ok(())
}

#[tokio::test]
async fn relative_guardian_manages_until_claimed() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Mateo Rivera", "role": "guardian", "relationship": "child",
                    "birth_date": "2022-03-01"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    assert_eq!(r.json["slug"], "mateo");
    // a birth date in the future or before 1900, or a country that is not two letters, is refused
    for bad in [
        json!({"birth_date": "2099-01-01"}),
        json!({"birth_date": "1850-01-01"}),
        json!({"country": "X1"}),
    ] {
        let mut body = json!({"display_name": "Nadie Rivera", "role": "guardian", "relationship": "child"});
        if let (Some(b), Some(extra)) = (body.as_object_mut(), bad.as_object()) {
            b.extend(extra.clone());
        }
        let r = alex.post("/api/household/profiles", &body).await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::UNPROCESSABLE_ENTITY, "bad_input"),
            "{bad}"
        );
    }
    let mateo: Uuid = serde_json::from_value(r.json["id"].clone())?;
    // the guardian grants Sam guardian too, with step-up
    let body = json!({"user_id": env.user("sam"), "profile": "mateo", "role": "guardian"});
    let r = env.stale(env.user("alex")).await?.put("/api/grants", &body).await?;
    assert_eq!(r.code(), "step_up_required");
    assert_eq!(alex.put("/api/grants", &body).await?.status, StatusCode::OK);
    assert_eq!(perm(&env, env.user("sam"), mateo).await?.role, "guardian");
    // a minor's sensitive genome switch stays off
    let r = alex.put("/api/profiles/mateo/sensitive", &json!({"ui": true})).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "minor"));
    // the caregiver of Carmen cannot manage her grants or locks, nor export
    let mut carmen = body.clone();
    carmen["profile"] = json!("carmen");
    carmen["role"] = json!("viewer");
    assert_eq!(alex.put("/api/grants", &carmen).await?.status, StatusCode::FORBIDDEN);
    let r = alex
        .put("/api/profiles/carmen/locks", &json!({"locks": ["read:labs"]}))
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = alex.post("/api/profiles/carmen/export", &json!({"fmt": "zip"})).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // nobody becomes owner through a grant, and the owner's grant does not change
    let mut owner = body.clone();
    owner["role"] = json!("owner");
    let r = alex.put("/api/grants", &owner).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        r.json["detail"][0]["msg"],
        "Input should be 'guardian', 'caregiver' or 'viewer'"
    );
    let own = json!({"user_id": env.user("alex"), "profile": "alex", "role": "viewer"});
    let r = alex.put("/api/grants", &own).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "owner_grant"));
    let r = alex
        .put(
            "/api/grants",
            &json!({"user_id": env.user("sam"), "profile": "mateo", "role": "viewer",
                                    "categories": ["read:nope"]}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["detail"]["message"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("Unknown categories ['read:nope']")
        )
    );
    Ok(())
}

#[tokio::test]
async fn invite_claims_profile() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    // Alex is Carmen's caregiver: he may invite her to claim her own profile, nothing more
    let inv = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Carmen Ortega", "claim_profile": "carmen"}),
        )
        .await?;
    assert_eq!(inv.status, StatusCode::CREATED, "{:?}", inv.json);
    let code = inv.json["code"].as_str().unwrap_or_default().to_string();
    assert!(
        inv.json["url"]
            .as_str()
            .unwrap_or_default()
            .ends_with(&format!("/enroll?code={code}"))
    );
    assert_eq!(inv.json["expires_in_days"], 7);
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam
        .post(
            "/api/household/invites",
            &json!({"display_name": "x", "claim_profile": "carmen"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let mut carmen = env.anon();
    let info = carmen.get(&format!("/api/auth/invite/{code}")).await?.json;
    assert_eq!(
        (&info["display_name"], &info["claims_profile"]),
        (&json!("Carmen Ortega"), &json!(true))
    );
    let mut key = SoftKey::default();
    let opts = carmen
        .post("/api/auth/enroll/begin", &json!({"code": code}))
        .await?
        .json;
    let done = carmen
        .post(
            "/api/auth/enroll/finish",
            &json!({"code": code, "credential": key.create(&opts, None)}),
        )
        .await?;
    assert_eq!(done.status, StatusCode::OK, "{:?}", done.json);
    assert_eq!(done.json["recovery_codes"].as_array().map(Vec::len), Some(10));
    let household = carmen.get("/api/household").await?.json;
    let mine: Vec<(Value, Value, Value)> = household["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| (p["slug"].clone(), p["role"].clone(), p["is_self"].clone()))
        .collect();
    assert_eq!(mine, vec![(json!("carmen"), json!("owner"), json!(true))]);
    // the invite is used up
    let r = env.anon().get(&format!("/api/auth/invite/{code}")).await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // Alex keeps his caregiver grant; now Carmen manages it
    assert_eq!(
        perm(&env, env.user("alex"), env.profile("carmen")).await?.role,
        "caregiver"
    );
    let body = json!({"user_id": env.user("alex"), "profile": "carmen", "role": "viewer"});
    assert_eq!(carmen.put("/api/grants", &body).await?.status, StatusCode::OK);
    assert_eq!(
        perm(&env, env.user("alex"), env.profile("carmen")).await?.role,
        "viewer"
    );
    let r = carmen
        .delete(&format!("/api/grants?user_id={}&profile=carmen", env.user("alex")))
        .await?;
    assert_eq!(r.status, StatusCode::OK);
    let mut c = env.pool().acquire().await?;
    let p = Principal::session(env.user("alex"), env.fam().household_id);
    let slugs: BTreeSet<String> = accessible_profiles(&mut c, &p)
        .await?
        .into_iter()
        .map(|x| x.profile.slug)
        .collect();
    assert!(!slugs.contains("carmen"));
    Ok(())
}

#[tokio::test]
async fn locks_and_switches() -> R {
    let env = Env::new(true).await?;
    let (alex_id, sam_id, alex_p) = (env.user("alex"), env.user("sam"), env.profile("alex"));
    let mut alex = env.as_user(alex_id).await?;
    let mut stale = env.stale(alex_id).await?;
    // adding a lock narrows access: no step-up
    assert!(perm(&env, sam_id, alex_p).await?.scopes.contains("read:summary"));
    let r = stale
        .put("/api/profiles/alex/locks", &json!({"locks": ["read:summary"]}))
        .await?;
    assert_eq!(r.json["locks"], json!(["read:summary"]));
    assert!(!perm(&env, sam_id, alex_p).await?.scopes.contains("read:summary"));
    assert!(
        perm(&env, alex_id, alex_p).await?.scopes.contains("read:summary"),
        "not the owner"
    );
    // removing it widens access: step-up
    let r = stale.put("/api/profiles/alex/locks", &json!({"locks": []})).await?;
    assert_eq!(r.code(), "step_up_required");
    assert_eq!(
        alex.put("/api/profiles/alex/locks", &json!({"locks": []}))
            .await?
            .status,
        StatusCode::OK
    );
    let r = alex
        .put("/api/profiles/alex/locks", &json!({"locks": ["read:nope"]}))
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // switches: on needs step-up, off does not
    let r = stale
        .put("/api/profiles/alex/sensitive", &json!({"agents": true}))
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = alex
        .put("/api/profiles/alex/sensitive", &json!({"ui": true, "agents": true}))
        .await?;
    assert_eq!(r.json, json!({"ok": true, "ui": true, "agents": true}));
    let r = stale
        .put("/api/profiles/alex/sensitive", &json!({"agents": false}))
        .await?;
    assert_eq!(r.json["agents"], false);
    let args: Vec<String> =
        sqlx::query_scalar("select args_summary from audit_event where action = 'consent_change' order by id")
            .fetch_all(env.pool())
            .await?;
    assert_eq!(args, ["ui=True;agents=True", "ui=None;agents=False"]);
    Ok(())
}

#[tokio::test]
async fn audit_viewer_scope() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    for (actor, profile) in [("sam", "alex"), ("alex", "carmen"), ("alex", "sam")] {
        write_audit(
            &mut c,
            &AuditEvent {
                actor_id: Some(env.user(actor)),
                tool: Some("GET /x".into()),
                profile_id: Some(env.profile(profile)),
                ..AuditEvent::new("user", "ui", "read")
            },
        )
        .await?;
    }
    drop(c);
    let pairs = |v: &Value| -> BTreeSet<(String, String)> {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| {
                (
                    e["actor"].as_str().unwrap_or_default().to_string(),
                    e["profile"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    };
    let alex = env.as_user(env.user("alex")).await?.get("/api/audit").await?.json;
    let mine = pairs(&alex);
    assert!(
        mine.contains(&("Sam Rivera".into(), "alex".into())),
        "who read my profile"
    );
    assert!(
        mine.contains(&("Alex Rivera".into(), "carmen".into())) && mine.contains(&("Alex Rivera".into(), "sam".into()))
    );
    let sam = env.as_user(env.user("sam")).await?.get("/api/audit").await?.json;
    assert!(pairs(&sam).contains(&("Alex Rivera".into(), "sam".into())));
    // Sam is only a viewer of Alex: he does not see who else read Alex, nor Alex's caregiving reads
    assert!(!pairs(&sam).contains(&("Alex Rivera".into(), "carmen".into())));
    let filtered = env
        .as_user(env.user("alex"))
        .await?
        .get("/api/audit?profile=alex")
        .await?
        .json;
    let profiles: BTreeSet<String> = pairs(&filtered).into_iter().map(|(_, p)| p).collect();
    assert_eq!(profiles, BTreeSet::from(["alex".to_string()]));
    let r = env
        .as_user(env.user("sam"))
        .await?
        .get("/api/audit?profile=carmen")
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // paging
    let mut a = env.as_user(env.user("alex")).await?;
    let page = a.get("/api/audit?limit=1").await?.json;
    let next = page["next_before"].as_i64().unwrap_or_default();
    assert!(next > 0 && page["items"].as_array().map(Vec::len) == Some(1));
    let rest = a.get(&format!("/api/audit?before={next}")).await?.json;
    assert!(
        rest["items"]
            .as_array()
            .is_some_and(|i| i.iter().all(|e| e["id"].as_i64() < Some(next)))
    );
    assert_eq!(
        a.get("/api/audit?limit=0").await?.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        a.get("/api/audit?limit=x").await?.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    Ok(())
}

// A server-side revocation (a replayed OAuth code) has no token row, only the app's name: the log names
// the app that lost its access, not "deleted token".
#[tokio::test]
async fn audit_names_the_app_of_a_tokenless_row() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    write_audit(
        &mut c,
        &AuditEvent {
            actor_id: Some(env.user("alex")),
            client: Some("Agente de ejemplo".into()),
            ..AuditEvent::new("token", "mcp", "oauth_reuse_revoked")
        },
    )
    .await?;
    drop(c);
    let log = env.as_user(env.user("alex")).await?.get("/api/audit").await?.json;
    let row = log["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["action"] == "oauth_reuse_revoked")
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["actor"], "Agente de ejemplo (token)");
    Ok(())
}

// What agents did stays findable however many pages the person opened since: `via=mcp` filters on the
// server, so a page of 60 is never all page views.
#[tokio::test]
async fn audit_filters_by_channel() -> R {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    write_audit(
        &mut c,
        &AuditEvent {
            actor_id: Some(env.user("alex")),
            tool: Some("get_trend".into()),
            profile_id: Some(env.profile("alex")),
            ..AuditEvent::new("user", "mcp", "mcp")
        },
    )
    .await?;
    for _ in 0..3 {
        write_audit(
            &mut c,
            &AuditEvent {
                actor_id: Some(env.user("alex")),
                profile_id: Some(env.profile("alex")),
                ..AuditEvent::new("user", "ui", "dashboard")
            },
        )
        .await?;
    }
    drop(c);
    let mut a = env.as_user(env.user("alex")).await?;
    let page = a.get("/api/audit?limit=2&via=mcp").await?.json;
    let vias: Vec<&str> = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["via"].as_str())
        .collect();
    assert_eq!(vias, vec!["mcp"], "{page}");
    let all = a.get("/api/audit?limit=2").await?.json;
    assert!(
        all["items"]
            .as_array()
            .is_some_and(|i| i.iter().all(|e| e["via"] == "ui"))
    );
    Ok(())
}

// A typo in the channel ('agent' for 'mcp') is a bad request that names the allowed values, never an
// empty page that reads as "no agent activity".
#[tokio::test]
async fn audit_refuses_an_unknown_channel() -> R {
    let env = Env::new(true).await?;
    let mut a = env.as_user(env.user("alex")).await?;
    let r = a.get("/api/audit?via=agent").await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "bad_input"),
        "{}",
        r.json
    );
    let msg = r.json.to_string();
    assert!(msg.contains("mcp, ui or api"), "{msg}");
    assert_eq!(a.get("/api/audit?via=ui").await?.status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn guardian_stops_managing_once_claimed() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let kid = alex
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Mateo Rivera", "role": "guardian"}),
        )
        .await?
        .json;
    let (kid_id, slug): (Uuid, String) = (
        serde_json::from_value(kid["id"].clone())?,
        serde_json::from_value(kid["slug"].clone())?,
    );
    let path = format!("/api/profiles/{slug}/locks");
    assert_eq!(alex.put(&path, &json!({"locks": []})).await?.status, StatusCode::OK);
    let mut tx = env.pool().begin().await?;
    let (_, code) = household::invite_member(
        &mut tx,
        env.fam().household_id,
        env.user("alex"),
        "Mateo Rivera",
        "es",
        Some(kid_id),
    )
    .await?;
    household::redeem_invite(&mut tx, &code).await?;
    tx.commit().await?;
    assert_eq!(
        perm(&env, env.user("alex"), kid_id).await?.role,
        "guardian",
        "the grant stays"
    );
    assert_eq!(
        alex.put(&path, &json!({"locks": []})).await?.status,
        StatusCode::FORBIDDEN
    );
    let r = alex
        .post(&format!("/api/profiles/{slug}/export"), &json!({"fmt": "zip"}))
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn a_relatives_profile_always_has_a_manager() -> R {
    let env = Env::new(true).await?;
    let r = env
        .as_user(env.user("alex"))
        .await?
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Pilar Ortega", "role": "caregiver"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::BAD_REQUEST, "bad_input"));
    Ok(())
}

#[tokio::test]
async fn a_guardian_cannot_drop_the_last_managers_grant() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Nadie Rivera", "role": "guardian", "relationship": "child"}),
        )
        .await?;
    assert_eq!(
        (r.status, r.json["slug"].as_str()),
        (StatusCode::CREATED, Some("nadie")),
        "{}",
        r.json
    );
    let nadie: Uuid = serde_json::from_value(r.json["id"].clone())?;
    let own = format!("/api/grants?user_id={}&profile=nadie", env.user("alex"));
    let r = alex.delete(&own).await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::CONFLICT, "last_manager"),
        "{}",
        r.json
    );
    assert_eq!(perm(&env, env.user("alex"), nadie).await?.role, "guardian");
    for change in [
        json!({"user_id": env.user("alex"), "profile": "nadie", "role": "viewer"}),
        json!({"user_id": env.user("alex"), "profile": "nadie", "role": "guardian",
               "expires_at": "2000-01-01T00:00:00Z"}),
    ] {
        let r = alex.put("/api/grants", &change).await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "last_manager"),
            "{change}: {}",
            r.json
        );
        assert_eq!(perm(&env, env.user("alex"), nadie).await?.role, "guardian", "{change}");
    }
    Ok(())
}

#[tokio::test]
async fn a_guardian_can_drop_their_grant_while_another_manager_remains() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Nadie Rivera", "role": "guardian", "relationship": "child"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let nadie: Uuid = serde_json::from_value(r.json["id"].clone())?;
    let sam = json!({"user_id": env.user("sam"), "profile": "nadie", "role": "guardian"});
    let r = alex.put("/api/grants", &sam).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = alex
        .delete(&format!("/api/grants?user_id={}&profile=nadie", env.user("alex")))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(perm(&env, env.user("sam"), nadie).await?.role, "guardian");
    Ok(())
}

#[tokio::test]
async fn a_caregiver_cannot_take_over_a_managed_profile_with_a_claim_invite() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    // Alex is Lucía's guardian and makes Sam her caregiver: Sam may not send the claim invite
    let grant = json!({"user_id": env.user("sam"), "profile": "lucia", "role": "caregiver"});
    assert_eq!(alex.put("/api/grants", &grant).await?.status, StatusCode::OK);
    let r = sam
        .post(
            "/api/household/invites",
            &json!({"display_name": "Lucía Rivera", "claim_profile": "lucia"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"));
    // the guardian may
    let r = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Lucía Rivera", "claim_profile": "lucia"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED);
    // a caregiver's invite for a profile nobody manages stops working once someone does
    let inv = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Carmen Ortega", "claim_profile": "carmen"}),
        )
        .await?;
    assert_eq!(inv.status, StatusCode::CREATED);
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         select $1, $2, 'guardian', categories from profile_grant where user_id = $3 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("carmen"))
    .bind(env.user("alex"))
    .execute(env.pool())
    .await?;
    let code = inv.json["code"].clone();
    let mut carmen = env.anon();
    let mut key = SoftKey::default();
    let opts = carmen
        .post("/api/auth/enroll/begin", &json!({"code": code}))
        .await?
        .json;
    let r = carmen
        .post(
            "/api/auth/enroll/finish",
            &json!({"code": code, "credential": key.create(&opts, None)}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::BAD_REQUEST, "invite_invalid"));
    assert_eq!(
        perm(&env, env.user("sam"), env.profile("carmen")).await?.role,
        "guardian"
    );
    Ok(())
}

#[tokio::test]
async fn only_an_owner_invites_a_member() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Pilar Ortega", "locale": "en"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Pilar Ortega", "locale": "xx"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let members = alex.get("/api/household").await?.json["members"].clone();
    let pilar = members
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["display_name"] == "Pilar Ortega")
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        (&pilar["enrolled"], &pilar["invite_pending"]),
        (&json!(false), &json!(true))
    );
    Ok(())
}

#[tokio::test]
async fn unenrolled_invitee_can_be_renamed_and_removed() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;

    // Invite a member with a mistaken name, then let the invite expire.
    let inv = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Pasted Mistake", "locale": "en"}),
        )
        .await?;
    assert_eq!(inv.status, StatusCode::CREATED);
    let uid = inv.json["user_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing user_id"))?
        .to_string();
    let uid_uuid = Uuid::parse_str(&uid)?;
    sqlx::query("update auth_challenge set expires_at = now() - interval '1 day' where user_id = $1")
        .bind(uid_uuid)
        .execute(env.pool())
        .await?;

    // Confirm the expired invitee is listed with enrolled=false, invite_pending=false.
    let members = alex.get("/api/household").await?.json["members"].clone();
    let found = members
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["user_id"] == uid)
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        (&found["display_name"], &found["enrolled"], &found["invite_pending"]),
        (&json!("Pasted Mistake"), &json!(false), &json!(false))
    );

    // A non-owner (viewer-only member) cannot rename or remove an invitee.
    let viewer_id: Uuid = sqlx::query_scalar(
        "insert into app_user (household_id, display_name, locale) \
         select household_id, 'Viewer Guest', 'en' from app_user where id = $1 returning id",
    )
    .bind(env.user("alex"))
    .fetch_one(env.pool())
    .await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) values ($1, $2, 'viewer', array['labs'])",
    )
    .bind(viewer_id)
    .bind(env.profile("alex"))
    .execute(env.pool())
    .await?;
    let mut viewer = env.as_user(viewer_id).await?;
    let r = viewer
        .put(
            &format!("/api/household/members/{uid}"),
            &json!({"display_name": "Should Fail"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = viewer.delete(&format!("/api/household/members/{uid}")).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // An enrolled member cannot be renamed or removed through these routes.
    let sam_id = env.user("sam");
    let r = alex
        .put(
            &format!("/api/household/members/{sam_id}"),
            &json!({"display_name": "Not Allowed"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "member_enrolled"));
    let r = alex.delete(&format!("/api/household/members/{sam_id}")).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "member_enrolled"));

    // Owner renames the expired invitee.
    let r = alex
        .put(
            &format!("/api/household/members/{uid}"),
            &json!({"display_name": "Elena Ruiz"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["display_name"], "Elena Ruiz");
    let members = alex.get("/api/household").await?.json["members"].clone();
    let renamed = members
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["user_id"] == uid)
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(renamed["display_name"], "Elena Ruiz");

    // Owner removes the expired invitee; they disappear from GET /api/household.
    let r = alex.delete(&format!("/api/household/members/{uid}")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["removed"], true);
    let members = alex.get("/api/household").await?.json["members"].clone();
    let gone = members.as_array().into_iter().flatten().find(|m| m["user_id"] == uid);
    assert!(gone.is_none(), "removed invitee still listed: {gone:?}");

    Ok(())
}

#[tokio::test]
async fn invitee_management_preserves_guardian_auth_and_protects_grants() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.login(env.user("alex"), true, "passkey").await?;
    let alex_profile = env.profile("alex");

    // Create a guardian user who manages ONLY an unclaimed child profile (not an owner of any profile).
    let guardian_id: Uuid = sqlx::query_scalar(
        "insert into app_user (household_id, display_name, locale) \
         select household_id, 'Guardian Only', 'en' from app_user where id = $1 returning id",
    )
    .bind(env.user("alex"))
    .fetch_one(env.pool())
    .await?;
    let child_id: Uuid = sqlx::query_scalar(
        "insert into profile (household_id, slug, display_name, relationship, birth_date) \
         select household_id, 'child-claim-test', 'Child Claim', 'child', '2005-01-01' \
         from app_user where id = $1 returning id",
    )
    .bind(env.user("alex"))
    .fetch_one(env.pool())
    .await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'guardian', '{}', $3)",
    )
    .bind(child_id)
    .bind(guardian_id)
    .bind(env.user("alex"))
    .execute(env.pool())
    .await?;
    let mut guardian = env.login(guardian_id, true, "passkey").await?;

    // Owner creates an unrelated invitee; guardian creates a claim invitee for child-claim-test.
    let other_inv = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Other Invitee", "locale": "en"}),
        )
        .await?;
    assert_eq!(other_inv.status, StatusCode::CREATED);
    let other_uid = other_inv.json["user_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing other user_id"))?
        .to_string();

    let claim_inv = guardian
        .post(
            "/api/household/invites",
            &json!({"display_name": "Claim Typo", "locale": "en", "claim_profile": "child-claim-test"}),
        )
        .await?;
    assert_eq!(claim_inv.status, StatusCode::CREATED, "{}", claim_inv.json);
    let claim_uid = claim_inv.json["user_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing claim user_id"))?
        .to_string();
    let claim_uuid = Uuid::parse_str(&claim_uid)?;

    // Simulate challenge cleanup (> 1 day expired): delete the auth_challenge row.
    sqlx::query("delete from auth_challenge where user_id = $1")
        .bind(claim_uuid)
        .execute(env.pool())
        .await?;

    // GET /api/household reports per-member can_manage: true for claim_uid, false for other_uid.
    let members = guardian.get("/api/household").await?.json["members"].clone();
    let find_m = |id: &str| {
        members
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["user_id"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(find_m(&claim_uid)["can_manage"], true);
    assert_eq!(find_m(&other_uid)["can_manage"], false);

    // Guardian can still rename claim_uid even after auth_challenge was pruned.
    let r = guardian
        .put(
            &format!("/api/household/members/{claim_uid}"),
            &json!({"display_name": "Claim Fixed"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);

    // If alex grants claim_uuid access to alex's own profile, guardian cannot remove claim_uuid
    // because guardian does not manage alex's profile, and GET /api/household reports can_remove=false.
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'viewer', array['read:labs'], $3)",
    )
    .bind(alex_profile)
    .bind(claim_uuid)
    .bind(env.user("alex"))
    .execute(env.pool())
    .await?;
    let members = guardian.get("/api/household").await?.json["members"].clone();
    let claim_m = members
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["user_id"] == claim_uid)
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(claim_m["can_manage"], true);
    assert_eq!(claim_m["can_remove"], false);
    let r = guardian.delete(&format!("/api/household/members/{claim_uid}")).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);

    // Removing the cross-profile grant and granting access on child_id instead:
    // removing an invitee who holds a grant requires fresh step-up.
    sqlx::query("delete from profile_grant where profile_id = $1 and user_id = $2")
        .bind(alex_profile)
        .bind(claim_uuid)
        .execute(env.pool())
        .await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'viewer', array['read:labs'], $3)",
    )
    .bind(child_id)
    .bind(claim_uuid)
    .bind(guardian_id)
    .execute(env.pool())
    .await?;
    // Expire guardian's step_up_at so the session is no longer fresh.
    sqlx::query("update user_session set step_up_at = now() - interval '1 hour' where user_id = $1")
        .bind(guardian_id)
        .execute(env.pool())
        .await?;
    let r = guardian.delete(&format!("/api/household/members/{claim_uid}")).await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "step_up_required"));

    // After fresh step-up, guardian can remove claim_uuid and its grant.
    sqlx::query("update user_session set step_up_at = now() where user_id = $1")
        .bind(guardian_id)
        .execute(env.pool())
        .await?;
    let r = guardian.delete(&format!("/api/household/members/{claim_uid}")).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["removed"], true);

    Ok(())
}

/// Wait until another backend of this test's database waits for a lock.
async fn until_a_backend_waits_on_a_lock(env: &Env) -> R {
    for _ in 0..500 {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and pid <> pg_backend_pid())",
        )
        .fetch_one(env.pool())
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    anyhow::bail!("no request waited for the lock")
}

async fn invite(client: &mut support::Client, name: &str) -> anyhow::Result<(Uuid, String)> {
    let inv = client
        .post("/api/household/invites", &json!({"display_name": name, "locale": "en"}))
        .await?;
    assert_eq!(inv.status, StatusCode::CREATED, "{}", inv.json);
    let uid = Uuid::parse_str(inv.json["user_id"].as_str().unwrap_or_default())?;
    let code = inv.json["code"].as_str().unwrap_or_default().to_string();
    Ok((uid, code))
}

#[tokio::test]
async fn an_invitee_cannot_be_renamed_to_a_password_login_name_where_a_password_is_the_login() -> R {
    let env = Env::new(true).await?;
    sqlx::query("update app_user set display_name = 'Alex', password_hash = 'synthetic-hash' where id = $1")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    // On a plain LAN address no passkey can be made, so members enroll with a password and the name
    // is the login identifier.
    let mut lan = env.anon_at(LAN);
    env.log_in(&mut lan, env.user("alex"), true, "passkey").await?;
    let (uid, code) = invite(&mut lan, "New Member").await?;
    let rename = |name: &str| json!({"display_name": name});
    let r = lan
        .put(&format!("/api/household/members/{uid}"), &rename("alex"))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "name_taken"), "{}", r.json);
    let r = lan
        .put(&format!("/api/household/members/{uid}"), &rename("Alexandra"))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);

    // Where passkeys are possible, the name is no login identifier: a shared name stays allowed. The
    // same invite redeemed on the LAN address then shows why the rename above must be refused.
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .put(&format!("/api/household/members/{uid}"), &rename("ALEX"))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = env
        .anon_at(LAN)
        .post(
            "/api/auth/enroll/password",
            &json!({"code": code, "password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "name_taken"), "{}", r.json);
    Ok(())
}

#[tokio::test]
async fn an_invite_cannot_take_a_password_login_name_where_a_password_is_the_login() -> R {
    let env = Env::new(true).await?;
    sqlx::query("update app_user set display_name = 'Alex', password_hash = 'synthetic-hash' where id = $1")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    let body = json!({"display_name": "ALEX", "locale": "en"});
    let mut lan = env.anon_at(LAN);
    env.log_in(&mut lan, env.user("alex"), true, "passkey").await?;
    let r = lan.post("/api/household/invites", &body).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "name_taken"), "{}", r.json);
    // Where passkeys are possible, the name is no login identifier: a shared name stays allowed.
    let r = env
        .as_user(env.user("alex"))
        .await?
        .post("/api/household/invites", &body)
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    Ok(())
}

#[tokio::test]
async fn an_invitee_removal_decides_on_the_callers_authority_after_its_lock() -> R {
    let env = Env::new(true).await?;
    let guardian_id: Uuid = sqlx::query_scalar(
        "insert into app_user (household_id, display_name, locale) \
         select household_id, 'Guardian Only', 'en' from app_user where id = $1 returning id",
    )
    .bind(env.user("alex"))
    .fetch_one(env.pool())
    .await?;
    let child_id: Uuid = sqlx::query_scalar(
        "insert into profile (household_id, slug, display_name, relationship, birth_date) \
         select household_id, 'child-claim-race', 'Child Claim', 'child', '2005-01-01' \
         from app_user where id = $1 returning id",
    )
    .bind(env.user("alex"))
    .fetch_one(env.pool())
    .await?;
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'guardian', '{}', $3)",
    )
    .bind(child_id)
    .bind(guardian_id)
    .bind(env.user("alex"))
    .execute(env.pool())
    .await?;
    let mut guardian = env.login(guardian_id, true, "passkey").await?;
    let inv = guardian
        .post(
            "/api/household/invites",
            &json!({"display_name": "Claim Invitee", "locale": "en", "claim_profile": "child-claim-race"}),
        )
        .await?;
    assert_eq!(inv.status, StatusCode::CREATED, "{}", inv.json);
    let uid = Uuid::parse_str(inv.json["user_id"].as_str().unwrap_or_default())?;

    // The removal waits for the invitee's row; meanwhile the guardian's grant is revoked.
    let mut blocker = env.pool().begin().await?;
    sqlx::query("select 1 from app_user where id = $1 for update")
        .bind(uid)
        .execute(&mut *blocker)
        .await?;
    let removal = tokio::spawn(async move { guardian.delete(&format!("/api/household/members/{uid}")).await });
    until_a_backend_waits_on_a_lock(&env).await?;
    sqlx::query("delete from profile_grant where profile_id = $1 and user_id = $2")
        .bind(child_id)
        .bind(guardian_id)
        .execute(&mut *blocker)
        .await?;
    blocker.commit().await?;
    let r = removal.await??;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    let active: bool = sqlx::query_scalar("select disabled_at is null from app_user where id = $1")
        .bind(uid)
        .fetch_one(env.pool())
        .await?;
    assert!(active, "the removal ran on the revoked grant");
    Ok(())
}

#[tokio::test]
async fn enrollment_takes_the_invitees_row_before_its_invite_as_removal_does() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;

    // Removal wins: it holds the invitee's row, so enrollment waits before it touches the invite.
    let (uid, code) = invite(&mut alex, "Racing Invitee").await?;
    let mut removal = env.pool().begin().await?;
    sqlx::query("select 1 from app_user where id = $1 for update")
        .bind(uid)
        .execute(&mut *removal)
        .await?;
    let enrollment_code = code.clone();
    let mut lan = env.anon_at(LAN);
    let enrollment = tokio::spawn(async move {
        lan.post(
            "/api/auth/enroll/password",
            &json!({"code": enrollment_code, "password": "a long synthetic pass"}),
        )
        .await
    });
    until_a_backend_waits_on_a_lock(&env).await?;
    // The invite row is free: the removal can delete it without waiting for the enrollment.
    let free: Option<i32> =
        sqlx::query_scalar("select 1 from auth_challenge where user_id = $1 and purpose = 'invite' for update nowait")
            .bind(uid)
            .fetch_optional(&mut *removal)
            .await?;
    assert_eq!(free, Some(1));
    for sql in [
        "delete from auth_challenge where user_id = $1",
        "update app_user set disabled_at = now(), display_name = 'Removed invitee' where id = $1",
    ] {
        sqlx::query(sql).bind(uid).execute(&mut *removal).await?;
    }
    removal.commit().await?;
    let r = enrollment.await??;
    assert_eq!(r.code(), "invite_invalid", "{}", r.json);

    // Enrollment wins: the removal then finds an enrolled member.
    let (uid, code) = invite(&mut alex, "Quick Invitee").await?;
    let r = env
        .anon_at(LAN)
        .post(
            "/api/auth/enroll/password",
            &json!({"code": code, "password": "a long synthetic pass"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let r = alex.delete(&format!("/api/household/members/{uid}")).await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::CONFLICT, "member_enrolled"),
        "{}",
        r.json
    );
    Ok(())
}

/// Marta and Luis: two logins of Alex's household that hold nothing but a guardian grant on `nadie`, a
/// profile without a login, so each may close their login or drop their grant while the other stays.
struct TwoGuardians {
    env: Env,
    hh: Uuid,
    nadie: Uuid,
    marta: Uuid,
    luis: Uuid,
}

async fn two_guardians() -> anyhow::Result<TwoGuardians> {
    let env = Env::new(true).await?;
    let mut c = env.pool().acquire().await?;
    let hh: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(env.user("alex"))
        .fetch_one(&mut *c)
        .await?;
    let marta = create_user(&mut c, hh, "Marta Rivera", "es", None).await?;
    let luis = create_user(&mut c, hh, "Luis Rivera", "es", None).await?;
    let nadie = relative(&mut c, hh, marta, "Nadie Rivera").await?;
    set_grant(&mut c, luis, nadie, "guardian", None, Some(marta), None).await?;
    drop(c);
    Ok(TwoGuardians {
        env,
        hh,
        nadie,
        marta,
        luis,
    })
}

/// A profile without a login whose guardian is `by`.
async fn relative(c: &mut sqlx::PgConnection, hh: Uuid, by: Uuid, name: &str) -> anyhow::Result<Uuid> {
    let new = household::RelativeIn {
        household_id: hh,
        created_by: by,
        display_name: name,
        role: "guardian",
        relationship: Some("child"),
        ..Default::default()
    };
    let (id, _) = household::add_relative(c, &new)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(id)
}

impl TwoGuardians {
    async fn managers(&self) -> anyhow::Result<Vec<Uuid>> {
        self.managers_of(self.nadie).await
    }

    async fn managers_of(&self, profile: Uuid) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "select user_id from profile_grant where profile_id = $1 and role in ('owner', 'guardian')",
        )
        .bind(profile)
        .fetch_all(self.env.pool())
        .await?)
    }
}

/// Close `user`'s login in a transaction of its own, as `DELETE /api/account` does: the refusal's code, or
/// None once it closed.
fn close_login(pool: sqlx::PgPool, user: Uuid) -> tokio::task::JoinHandle<anyhow::Result<Option<String>>> {
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        match household::delete_account(&mut tx, user).await {
            Ok(_) => {
                tx.commit().await?;
                Ok(None)
            }
            Err(ownhealth_auth::AuthError::Refused { code, .. }) => Ok(Some(code.to_string())),
            Err(e) => Err(anyhow::anyhow!("{e:?}")),
        }
    })
}

async fn backend(tx: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(tx).await?)
}

/// Wait until a backend of this database waits for a lock that backend `holder` holds, or `task` has
/// ended without waiting.
async fn wait_for_holder<T>(pool: &sqlx::PgPool, holder: i32, task: &tokio::task::JoinHandle<T>) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting || task.is_finished() {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("nothing waited for backend {holder} within 30 s"))??;
    Ok(())
}

/// Two guardians who close their logins at the same moment: the first closes, the second is refused.
#[tokio::test]
async fn two_guardians_closing_at_once_leave_the_profile_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut first = pool.begin().await?;
    let holder = backend(&mut first).await?;
    household::delete_account(&mut first, g.marta)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let second = close_login(pool.clone(), g.luis);
    wait_for_holder(&pool, holder, &second).await?;
    first.commit().await?;
    let answer = second.await??;
    assert_eq!(
        (g.managers().await?, answer.as_deref()),
        (vec![g.luis], Some("last_manager")),
        "the second closure is refused and its guardian stays"
    );
    Ok(())
}

/// A guardian who drops their grant while the other guardian's login closes: the closure stands, the
/// grant change is refused.
#[tokio::test]
async fn a_grant_dropped_while_the_other_guardian_closes_leaves_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut luis = g.env.as_user(g.luis).await?;
    let mut closing = pool.begin().await?;
    let holder = backend(&mut closing).await?;
    household::delete_account(&mut closing, g.marta)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let own = format!("/api/grants?user_id={}&profile=nadie", g.luis);
    let dropping = tokio::spawn(async move { luis.delete(&own).await });
    wait_for_holder(&pool, holder, &dropping).await?;
    closing.commit().await?;
    let r = dropping.await??;
    assert_eq!(
        (g.managers().await?, r.status, r.code()),
        (vec![g.luis], StatusCode::CONFLICT, "last_manager"),
        "{}",
        r.json
    );
    Ok(())
}

/// A guardian whose login closes while the other guardian's grant is being removed: the removal stands,
/// the closure is refused.
#[tokio::test]
async fn a_login_closing_while_the_other_guardians_grant_goes_leaves_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    // the locks and the write of `DELETE /api/grants`, held before its commit
    let mut removing = pool.begin().await?;
    let holder = backend(&mut removing).await?;
    lock_profile(&mut removing, g.nadie, ProfileLock::NoKeyUpdate).await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(g.luis)
        .bind(g.nadie)
        .execute(&mut *removing)
        .await?;
    let closing = close_login(pool.clone(), g.marta);
    wait_for_holder(&pool, holder, &closing).await?;
    removing.commit().await?;
    let answer = closing.await??;
    assert_eq!(
        (g.managers().await?, answer.as_deref()),
        (vec![g.marta], Some("last_manager")),
        "the closure is refused and its guardian stays"
    );
    Ok(())
}

/// A login that is closing while it is made guardian of another profile, whose only other guardian then
/// closes too: the closing login starts over with that profile, waits for the other closure and is
/// refused.
#[tokio::test]
async fn a_grant_given_while_a_login_closes_still_leaves_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut c = pool.acquire().await?;
    let ana = create_user(&mut c, g.hh, "Ana Rivera", "es", None).await?;
    let teo = relative(&mut c, g.hh, ana, "Teo Rivera").await?;
    // Luis's closure has read his grants and waits for Nadie's profile
    let mut busy = pool.begin().await?;
    let holder = backend(&mut busy).await?;
    lock_profile(&mut busy, g.nadie, ProfileLock::NoKeyUpdate).await?;
    let luis = close_login(pool.clone(), g.luis);
    wait_for_holder(&pool, holder, &luis).await?;
    set_grant(&mut c, g.luis, teo, "guardian", None, Some(ana), None).await?;
    let mut closing = pool.begin().await?;
    let holder = backend(&mut closing).await?;
    household::delete_account(&mut closing, ana)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    busy.commit().await?;
    wait_for_holder(&pool, holder, &luis).await?;
    let waited = !luis.is_finished();
    closing.commit().await?;
    let answer = luis.await??;
    assert_eq!(
        (g.managers_of(teo).await?, waited, answer.as_deref()),
        (vec![g.luis], true, Some("last_manager")),
        "the closure is refused and Teo keeps the guardian it got"
    );
    Ok(())
}

/// A guardian who closes their login while they remove an invitee who is the other guardian: the removal
/// stands, the closure is refused.
#[tokio::test]
async fn a_login_closing_while_it_removes_an_invited_guardian_leaves_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut c = pool.acquire().await?;
    let (invitee, _) = household::invite_member(&mut c, g.hh, g.marta, "Nadie Rivera", "es", Some(g.nadie))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    set_grant(&mut c, invitee, g.nadie, "guardian", None, Some(g.marta), None).await?;
    sqlx::query("delete from profile_grant where user_id = $1")
        .bind(g.luis)
        .execute(&mut *c)
        .await?;
    // the removal has deleted the invitee's grant and waits for their invite
    let mut busy = pool.begin().await?;
    let holder = backend(&mut busy).await?;
    sqlx::query("select 1 from auth_challenge where user_id = $1 for update")
        .bind(invitee)
        .execute(&mut *busy)
        .await?;
    let mut marta = g.env.as_user(g.marta).await?;
    let removing = tokio::spawn(async move { marta.delete(&format!("/api/household/members/{invitee}")).await });
    wait_for_holder(&pool, holder, &removing).await?;
    let remover: i32 = sqlx::query_scalar("select pid from pg_stat_activity where $1 = any(pg_blocking_pids(pid))")
        .bind(holder)
        .fetch_one(&mut *c)
        .await?;
    let closing = close_login(pool.clone(), g.marta);
    wait_for_holder(&pool, remover, &closing).await?;
    busy.commit().await?;
    let r = removing.await??;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let answer = closing.await??;
    assert_eq!(
        (g.managers().await?, answer.as_deref()),
        (vec![g.marta], Some("last_manager")),
        "the closure is refused and its guardian stays"
    );
    Ok(())
}

/// The other guardian's grant ends while a closure waits for the profile: it no longer counts, though it
/// was live when the closure started.
#[tokio::test]
async fn a_grant_that_ends_while_a_closure_waits_leaves_a_manager() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut busy = pool.begin().await?;
    let holder = backend(&mut busy).await?;
    lock_profile(&mut busy, g.nadie, ProfileLock::NoKeyUpdate).await?;
    let closing = close_login(pool.clone(), g.marta);
    wait_for_holder(&pool, holder, &closing).await?;
    sqlx::query("update profile_grant set expires_at = clock_timestamp() where user_id = $1")
        .bind(g.luis)
        .execute(&mut *busy)
        .await?;
    busy.commit().await?;
    let answer = closing.await??;
    assert_eq!(answer.as_deref(), Some("last_manager"));
    assert!(g.managers().await?.contains(&g.marta), "the closing guardian stays");
    Ok(())
}

/// A login that adds a relative while it closes: the closure waits, finds the new profile and is refused.
/// A login already closed adds nobody.
#[tokio::test]
async fn a_relative_added_while_the_login_closes_keeps_its_guardian() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut adding = pool.begin().await?;
    let holder = backend(&mut adding).await?;
    let teo = relative(&mut adding, g.hh, g.luis, "Teo Rivera").await?;
    let closing = close_login(pool.clone(), g.luis);
    wait_for_holder(&pool, holder, &closing).await?;
    adding.commit().await?;
    let answer = closing.await??;
    let open: bool = sqlx::query_scalar("select disabled_at is null from app_user where id = $1")
        .bind(g.luis)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        (g.managers_of(teo).await?, open, answer.as_deref()),
        (vec![g.luis], true, Some("last_manager"))
    );
    assert_eq!(close_login(pool.clone(), g.marta).await??, None);
    let mut c = pool.acquire().await?;
    let late = relative(&mut c, g.hh, g.marta, "Leo Rivera").await;
    assert!(late.is_err_and(|e| e.to_string().contains("login_closed")));
    Ok(())
}

/// Enrollment that waits for the profile it claims does not hold the invited account: a grant change
/// takes the profile and then the account, and a closure takes several profiles, so holding it could
/// close a cycle of the three.
#[tokio::test]
async fn enrollment_waits_for_its_profile_before_it_holds_the_account() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut c = pool.acquire().await?;
    let (invitee, code) = household::invite_member(&mut c, g.hh, g.marta, "Nadie Rivera", "es", Some(g.nadie))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut busy = pool.begin().await?;
    let holder = backend(&mut busy).await?;
    lock_profile(&mut busy, g.nadie, ProfileLock::NoKeyUpdate).await?;
    let enrolling = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            household::redeem_invite(&mut tx, &code)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            tx.commit().await?;
            Ok::<_, anyhow::Error>(())
        })
    };
    wait_for_holder(&pool, holder, &enrolling).await?;
    assert!(!enrolling.is_finished(), "the enrollment waits for the profile");
    let account = sqlx::query("select 1 from app_user where id = $1 for share nowait")
        .bind(invitee)
        .execute(&mut *c)
        .await;
    assert!(account.is_ok(), "the waiting enrollment holds the account: {account:?}");
    busy.commit().await?;
    enrolling.await??;
    assert!(g.managers().await?.contains(&invitee), "the claim went through");
    Ok(())
}

/// The sender's grant ends while the claim of their invite waits for the profile: the claim is refused, as
/// the other guardian manages the profile now.
#[tokio::test]
async fn a_claim_whose_sender_loses_access_while_it_waits_is_refused() -> R {
    let g = two_guardians().await?;
    let pool = g.env.pool().clone();
    let mut c = pool.acquire().await?;
    let (invitee, code) = household::invite_member(&mut c, g.hh, g.marta, "Nadie Rivera", "es", Some(g.nadie))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut busy = pool.begin().await?;
    let holder = backend(&mut busy).await?;
    lock_profile(&mut busy, g.nadie, ProfileLock::NoKeyUpdate).await?;
    let claiming = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            let claimed = household::redeem_invite(&mut tx, &code).await;
            if claimed.is_ok() {
                tx.commit().await?;
            }
            Ok::<_, sqlx::Error>(claimed.map_err(|e| e.code().to_string()))
        })
    };
    wait_for_holder(&pool, holder, &claiming).await?;
    sqlx::query("update profile_grant set expires_at = clock_timestamp() where user_id = $1")
        .bind(g.marta)
        .execute(&mut *busy)
        .await?;
    busy.commit().await?;
    assert_eq!(claiming.await??, Err("invite_invalid".to_string()));
    assert!(!g.managers().await?.contains(&invitee), "the invitee owns nothing");
    Ok(())
}
