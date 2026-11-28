//! Correcting a profile's name, birth date, sex at birth and country (`PUT /api/profiles/{p}/identity`).
//! These values decide the reference ranges and whether a lab report matches the person, so a typo at
//! setup must be fixable: by whoever manages the profile, after step-up, with an audit row that keeps
//! the old and new values (names and dates hashed, codes as they are). The slug never changes.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_auth::tokens::{self, TokenIn, create_token};
use ownhealth_core::audit::hash_arg;
use serde_json::{Value, json};
use support::Env;
use uuid::Uuid;

type R = anyhow::Result<()>;

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Person {
    slug: String,
    display_name: String,
    birth_date: Option<chrono::NaiveDate>,
    sex_at_birth: Option<String>,
    country: Option<String>,
}

async fn person(env: &Env, profile: Uuid) -> anyhow::Result<Person> {
    Ok(
        sqlx::query_as("select slug, display_name, birth_date, sex_at_birth, country from profile where id = $1")
            .bind(profile)
            .fetch_one(env.pool())
            .await?,
    )
}

/// The `profile_change` audit rows of one profile: (actor, tool, args_summary).
async fn changes(env: &Env, profile: Uuid) -> anyhow::Result<Vec<(Option<Uuid>, Option<String>, Option<String>)>> {
    Ok(sqlx::query_as(
        "select actor_id, tool, args_summary from audit_event where action = 'profile_change' and profile_id = $1 \
         order by id",
    )
    .bind(profile)
    .fetch_all(env.pool())
    .await?)
}

fn date(s: &str) -> Option<chrono::NaiveDate> {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn household_profile<'a>(hh: &'a Value, slug: &str) -> &'a Value {
    hh["profiles"]
        .as_array()
        .and_then(|a| a.iter().find(|p| p["slug"] == slug))
        .unwrap_or(&Value::Null)
}

#[tokio::test]
async fn an_owner_corrects_their_own_name_and_birth_date() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    let mut c = env.as_user(env.user("alex")).await?;
    let body = json!({"display_name": "  Alex Rivera Gómez ", "birth_date": "1979-05-15", "sex_at_birth": "male", "country": "es"});
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["slug"], "alex");
    assert_eq!(r.json["changed"], json!(["display_name", "birth_date"]));
    assert_eq!(
        person(&env, alex).await?,
        Person {
            slug: "alex".into(),
            display_name: "Alex Rivera Gómez".into(),
            birth_date: date("1979-05-15"),
            sex_at_birth: Some("male".into()),
            country: Some("ES".into()),
        }
    );
    // one audit row with the old and new values, the name and the date only as hashes
    let rows = changes(&env, alex).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (actor, tool, args) = &rows[0];
    assert_eq!(*actor, Some(env.user("alex")));
    assert_eq!(tool.as_deref(), Some("PUT /api/profiles/identity"));
    let want = format!(
        "display_name={}>{};birth_date={}>{}",
        hash_arg("Alex Rivera"),
        hash_arg("Alex Rivera Gómez"),
        hash_arg("1979-05-14"),
        hash_arg("1979-05-15")
    );
    assert_eq!(args.as_deref(), Some(want.as_str()));
    // the household view gives the birth date of the profiles the caller manages, so a form can show it
    let hh = c.get("/api/household").await?.json;
    assert_eq!(household_profile(&hh, "alex")["birth_date"], "1979-05-15");
    assert_eq!(household_profile(&hh, "alex")["display_name"], "Alex Rivera Gómez");
    assert_eq!(household_profile(&hh, "lucia")["birth_date"], "2017-06-21");
    assert_eq!(
        household_profile(&hh, "carmen")["birth_date"],
        Value::Null,
        "a caregiver does not manage"
    );
    assert_eq!(
        household_profile(&hh, "sam")["birth_date"],
        Value::Null,
        "a viewer does not manage"
    );
    Ok(())
}

#[tokio::test]
async fn codes_go_to_the_audit_row_as_they_are_and_blanks_clear() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let mut c = env.as_user(env.user("sam")).await?;
    // Sam is Lucía's guardian too: a guardian of an unclaimed profile manages it
    let body = json!({"display_name": "Lucía Rivera", "birth_date": null, "sex_at_birth": "unknown", "country": "PT"});
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date", "sex_at_birth", "country"]));
    let now = person(&env, lucia).await?;
    assert_eq!(
        (now.birth_date, now.sex_at_birth.as_deref(), now.country.as_deref()),
        (None, Some("unknown"), Some("PT"))
    );
    let rows = changes(&env, lucia).await?;
    let want = format!(
        "birth_date={}>-;sex_at_birth=female>unknown;country=ES>PT",
        hash_arg("2017-06-21")
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, Some(env.user("sam")));
    assert_eq!(rows[0].2.as_deref(), Some(want.as_str()));
    // the same values again change nothing and write no row
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!([]));
    assert_eq!(changes(&env, lucia).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_guardian_corrects_a_childs_profile() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let mut c = env.as_user(env.user("alex")).await?;
    let body = json!({"display_name": "Lucía Rivera Ortega", "birth_date": "2017-06-12", "sex_at_birth": "female", "country": "ES"});
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let now = person(&env, lucia).await?;
    assert_eq!(
        (now.slug.as_str(), now.display_name.as_str(), now.birth_date),
        ("lucia", "Lucía Rivera Ortega", date("2017-06-12"))
    );
    assert_eq!(changes(&env, lucia).await?.len(), 1);
    // the profile list answers the new name and the age from the new date
    let ps = c.get("/api/profiles").await?.json;
    let p = ps
        .as_array()
        .and_then(|a| a.iter().find(|p| p["slug"] == "lucia"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(p["display_name"], "Lucía Rivera Ortega");
    assert_eq!(p["initials"], "LR");
    Ok(())
}

#[tokio::test]
async fn caregivers_viewers_and_a_stale_session_change_nothing() -> R {
    let env = Env::new(true).await?;
    let body = |name: &str| json!({"display_name": name, "birth_date": "1950-01-01", "sex_at_birth": "female", "country": "ES"});
    let before: Vec<Person> = {
        let mut v = Vec::new();
        for s in ["alex", "sam", "lucia", "carmen"] {
            v.push(person(&env, env.profile(s)).await?);
        }
        v
    };
    let mut alex = env.as_user(env.user("alex")).await?;
    // Alex is Carmen's caregiver and a viewer of Sam's profile: neither manages it
    for slug in ["carmen", "sam"] {
        let r = alex
            .put(&format!("/api/profiles/{slug}/identity"), &body("Someone Else"))
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::FORBIDDEN, "forbidden"),
            "{slug} {}",
            r.json
        );
    }
    // Sam is a viewer of Alex's profile
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam.put("/api/profiles/alex/identity", &body("Someone Else")).await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"), "{}", r.json);
    // the owner without a fresh step-up
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale.put("/api/profiles/alex/identity", &body("Alex Typo")).await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "step_up_required"),
        "{}",
        r.json
    );
    // an agent's token, even one of the owner with every scope on the profile
    let mut c = env.pool().acquire().await?;
    let pat = create_token(
        &mut c,
        &TokenIn {
            user_id: env.user("alex"),
            label: "agent",
            profile_ids: vec![env.profile("alex")],
            scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
            default_profile: None,
            days: tokens::DEFAULT_DAYS,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    drop(c);
    let bearer = format!("Bearer {pat}");
    let r = env
        .anon()
        .send(
            Method::PUT,
            "/api/profiles/alex/identity",
            Some(&body("Alex Typo")),
            &[("authorization", &bearer)],
        )
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"), "{}", r.json);
    let mut after = Vec::new();
    for s in ["alex", "sam", "lucia", "carmen"] {
        after.push(person(&env, env.profile(s)).await?);
    }
    assert_eq!(before, after);
    let n = env
        .scalar_i64("select count(*) from audit_event where action = 'profile_change'")
        .await?;
    assert_eq!(n, 0);
    Ok(())
}

#[tokio::test]
async fn the_values_are_checked_like_a_new_profile() -> R {
    let env = Env::new(true).await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let base =
        json!({"display_name": "Alex Rivera", "birth_date": "1979-05-14", "sex_at_birth": "male", "country": "ES"});
    for (change, status, code) in [
        (
            json!({"birth_date": "2099-01-01"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
        ),
        (
            json!({"birth_date": "1850-01-01"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
        ),
        (json!({"country": "X1"}), StatusCode::UNPROCESSABLE_ENTITY, "bad_input"),
        (json!({"display_name": "   "}), StatusCode::BAD_REQUEST, "bad_input"),
    ] {
        let mut body = base.clone();
        if let (Some(b), Some(extra)) = (body.as_object_mut(), change.as_object()) {
            b.extend(extra.clone());
        }
        let r = c.put("/api/profiles/alex/identity", &body).await?;
        assert_eq!((r.status, r.code()), (status, code), "{change} {}", r.json);
    }
    for change in [
        json!({"sex_at_birth": "other"}),
        json!({"display_name": "x".repeat(81)}),
        json!({"birth_date": "14/05/1979"}),
    ] {
        let mut body = base.clone();
        if let (Some(b), Some(extra)) = (body.as_object_mut(), change.as_object()) {
            b.extend(extra.clone());
        }
        let r = c.put("/api/profiles/alex/identity", &body).await?;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{change} {}", r.json);
    }
    assert_eq!(person(&env, env.profile("alex")).await?.display_name, "Alex Rivera");
    Ok(())
}

#[tokio::test]
async fn a_sister_or_brother_is_a_relationship_of_its_own() -> R {
    let env = Env::new(true).await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let r = c
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Marta Rivera", "role": "guardian", "relationship": "sibling", "sex_at_birth": "female"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let r = c
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Ana Prima", "role": "guardian", "relationship": "other"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let ps = c.get("/api/profiles").await?.json;
    let order: Vec<&str> = ps
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["relationship"].as_str())
        .collect();
    // the caller, then partner, children, parents, sisters and brothers, others
    assert_eq!(order, vec!["self", "partner", "child", "parent", "sibling", "other"]);
    Ok(())
}
