//! Correcting a profile's name, birth date, sex at birth and country (`PUT /api/profiles/{p}/identity`).
//! These values decide the reference ranges and whether a lab report matches the person, so a typo at
//! setup must be fixable: by whoever manages the profile, after step-up, with an audit row that names
//! the fields that changed (the codes with their old and new value, never a name or a date, not even
//! hashed). The slug never changes, and a minor's birth date cannot lift the minor rule.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use chrono::{Days, Months};
use ownhealth_auth::household;
use ownhealth_auth::tokens::{self, TokenIn, create_token};
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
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

async fn household_name(env: &Env) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select name from household where id = $1")
        .bind(env.fam().household_id)
        .fetch_one(env.pool())
        .await?)
}

async fn login_name(env: &Env, user: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select display_name from app_user where id = $1")
        .bind(user)
        .fetch_one(env.pool())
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

/// Store one printed result of `profile`, judged with the facts the profile has now.
async fn store_result(env: &Env, profile: Uuid, name: &str, value: &str, unit: &str, range: &str) -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    let mut tx = env.pool().begin().await?;
    let n = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: profile,
            printed_name: name,
            printed_value: value,
            printed_unit: Some(unit),
            printed_range: Some(range),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    commit_observation(
        &mut tx,
        &n.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The flag of the one current result of `profile` printed as `name`.
async fn flag_of(env: &Env, profile: Uuid, name: &str) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "select interpretation from observation where profile_id = $1 and printed_name = $2 \
         and status = 'current' and superseded_at is null",
    )
    .bind(profile)
    .bind(name)
    .fetch_one(env.pool())
    .await?)
}

/// Run the queued re-derivations as a worker does, and answer the profiles they were queued for.
async fn run_rederivations(env: &Env) -> anyhow::Result<Vec<Value>> {
    rederive_queued(env.pool()).await
}

async fn rederive_queued(pool: &sqlx::PgPool) -> anyhow::Result<Vec<Value>> {
    let mut tx = pool.begin().await?;
    let queued: Vec<Value> = sqlx::query_scalar(
        "update job set state = 'done', finished_at = now(), result = '{\"pregnancy\": \"judged\"}' \
         where kind = 'normalize.rederive' and state = 'queued' returning payload->'profile_id'",
    )
    .fetch_all(&mut *tx)
    .await?;
    for profile in &queued {
        let profile = profile.as_str().map(Uuid::parse_str).transpose()?;
        ownhealth_normalize::rederive(&mut tx, profile, None).await?;
    }
    tx.commit().await?;
    Ok(queued)
}

/// Issue 518: sex at birth picks the range a stored result is judged on, so correcting it judges the
/// stored results again. Correcting only the name queues nothing.
#[tokio::test]
async fn correcting_sex_at_birth_judges_the_stored_results_again() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    store_result(
        &env,
        alex,
        "Hemoglobin",
        "13.0",
        "g/dL",
        "Women: 12.0 - 16.0; Men: 13.5 - 17.5",
    )
    .await?;
    assert_eq!(flag_of(&env, alex, "Hemoglobin").await?.as_deref(), Some("L"));
    run_rederivations(&env).await?;
    let before = person(&env, alex).await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let mut body = json!({"display_name": "Alex Rivera Gómez", "birth_date": before.birth_date,
        "sex_at_birth": before.sex_at_birth, "country": before.country});
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        run_rederivations(&env).await?,
        Vec::<Value>::new(),
        "a name judges nothing"
    );

    body["sex_at_birth"] = json!("female");
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(run_rederivations(&env).await?, vec![json!(alex)]);
    assert_eq!(flag_of(&env, alex, "Hemoglobin").await?.as_deref(), Some("N"));

    // and back
    body["sex_at_birth"] = json!("male");
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(run_rederivations(&env).await?, vec![json!(alex)]);
    assert_eq!(flag_of(&env, alex, "Hemoglobin").await?.as_deref(), Some("L"));
    Ok(())
}

/// Issue 532: a result whose only range is for the other sex reads as not assessed everywhere, with the
/// range as the lab wrote it, never as normal: in the trend, and in the state alerts and summaries read.
#[tokio::test]
async fn a_result_with_a_range_for_the_other_sex_reads_as_not_assessed() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    store_result(&env, alex, "Syntheticmarker", "15.0", "g/dL", "Men: 13.5 - 17.5").await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let mut seen = Vec::new();
    for sex in ["male", "female", "male"] {
        sqlx::query("update profile set sex_at_birth = $2 where id = $1")
            .bind(alex)
            .bind(sex)
            .execute(env.pool())
            .await?;
        let mut tx = env.pool().begin().await?;
        ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
        tx.commit().await?;
        let group: String = sqlx::query_scalar(
            "select alias_group from observation where profile_id = $1 and printed_name = 'Syntheticmarker' limit 1",
        )
        .bind(alex)
        .fetch_one(env.pool())
        .await?;
        let r = c
            .get(&format!("/api/profiles/alex/trend?code={group}&window=all"))
            .await?;
        assert_eq!(r.status, StatusCode::OK, "{}", r.json);
        let point = r.json["points"][0].clone();
        assert_eq!(point["range"], "Men: 13.5 - 17.5", "{sex}: {point}");
        seen.push((point["flag"].clone(), point["status"].clone(), point["ref_low"].clone()));
    }
    assert_eq!(seen[1], (Value::Null, Value::Null, Value::Null), "as female: {seen:?}");
    for as_male in [&seen[0], &seen[2]] {
        assert_eq!(
            (&as_male.0, &as_male.2),
            (&json!("N"), &json!(13.5)),
            "as male: {seen:?}"
        );
    }
    Ok(())
}

/// Issue 518: the age on the day of the sample picks the range too, so correcting the birth date
/// judges the stored results again.
#[tokio::test]
async fn correcting_the_birth_date_judges_the_stored_results_again() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    store_result(
        &env,
        alex,
        "Ferritin",
        "60",
        "ng/mL",
        "Children: 20 - 50; Adults: 30 - 80",
    )
    .await?;
    assert_eq!(flag_of(&env, alex, "Ferritin").await?.as_deref(), Some("N"));
    run_rederivations(&env).await?;
    let before = person(&env, alex).await?;
    let mut tx = env.pool().begin().await?;
    household::set_identity(
        &mut tx,
        alex,
        &household::Identity {
            display_name: before.display_name,
            birth_date: date("2015-05-14"),
            sex_at_birth: before.sex_at_birth,
            country: before.country,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    assert_eq!(run_rederivations(&env).await?, vec![json!(alex)]);
    assert_eq!(flag_of(&env, alex, "Ferritin").await?.as_deref(), Some("H"));
    Ok(())
}

async fn backend(conn: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// Wait until a backend waits for a lock that backend `holder` holds, or `task` ended without waiting.
/// Answers the backend that waits.
async fn waits_for<T>(
    pool: &sqlx::PgPool,
    holder: i32,
    task: &tokio::task::JoinHandle<T>,
) -> anyhow::Result<Option<i32>> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)) limit 1",
            )
            .bind(holder)
            .fetch_optional(pool)
            .await?;
            if waiting.is_some() || task.is_finished() {
                return Ok(waiting);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("nothing waited for backend {holder} within 30 s"))?
}

/// Correct the birth date of `profile` to 2000 in `conn`, as the identity route does.
async fn correct_birth_date(conn: &mut sqlx::PgConnection, profile: Uuid) -> R {
    let (display_name, sex_at_birth, country) =
        sqlx::query_as("select display_name, sex_at_birth, country from profile where id = $1")
            .bind(profile)
            .fetch_one(&mut *conn)
            .await?;
    household::set_identity(
        conn,
        profile,
        &household::Identity {
            display_name,
            birth_date: date("2000-01-01"),
            sex_at_birth,
            country,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(())
}

/// The whole correction in the background: its commit, then the re-derivation it queued.
fn correction(pool: sqlx::PgPool, profile: Uuid) -> tokio::task::JoinHandle<R> {
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        correct_birth_date(&mut tx, profile).await?;
        tx.commit().await?;
        rederive_queued(&pool).await?;
        Ok(())
    })
}

/// The time a person moves the stored ferritin to: Alex is an adult then by the birth date on file
/// (1979) and ten years old by the corrected one (2000). On the stored day both make an adult, so the
/// correction of the birth date alone leaves the stored result as it is.
const MOVED_TO: &str = "2010-05-12T09:00:00+02:00";

/// A stored ferritin whose report prints a range per age, normal for an adult and high for a child.
async fn store_ferritin(env: &Env, profile: Uuid) -> anyhow::Result<Uuid> {
    store_result(
        env,
        profile,
        "Ferritin",
        "60",
        "ng/mL",
        "Children: 20 - 50; Adults: 30 - 80",
    )
    .await?;
    run_rederivations(env).await?;
    assert_eq!(flag_of(env, profile, "Ferritin").await?.as_deref(), Some("N"));
    let mut current = current_ferritin(env, profile).await?;
    assert_eq!(current.len(), 1);
    Ok(current.remove(0))
}

async fn current_ferritin(env: &Env, profile: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from observation where profile_id = $1 and printed_name = 'Ferritin' and status = 'current'",
    )
    .bind(profile)
    .fetch_all(env.pool())
    .await?)
}

/// Issue 523: a person corrects a stored result while the birth date is corrected. The result was
/// judged on the old date and is not saved yet: the correction waits for it, so its re-derivation
/// finds it.
#[tokio::test]
async fn a_correction_waits_for_an_entry_that_is_being_judged() -> R {
    use ownhealth_core::observations::{EffectiveTiming, correct_observation, get_observation_for_profile};
    use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    let stored = store_ferritin(&env, alex).await?;
    let timing = EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339(MOVED_TO)?);
    let mut entry = env.pool().begin().await?;
    let holder = backend(&mut entry).await?;
    let previous = get_observation_for_profile(&mut entry, alex, stored)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the stored result"))?;
    let prepared = prepare_manual_observation(
        &mut entry,
        &ManualBuildIn {
            profile_id: alex,
            user_id: env.user("alex"),
            name: "Ferritin",
            value: "60",
            value_cmp: None,
            unit: Some("ng/mL"),
            ref_low: None,
            ref_high: None,
            ref_text: None,
            timing,
            category: None,
            loinc: None,
            value_code: None,
            previous: Some(&previous),
            reproductive_facts: true,
            clear_range: false,
        },
    )
    .await?;
    assert_eq!(
        prepared.observation.interpretation.as_deref(),
        Some("N"),
        "judged as an adult's result"
    );
    let correcting = correction(env.pool().clone(), alex);
    waits_for(env.pool(), holder, &correcting).await?;
    correct_observation(
        &mut entry,
        &previous,
        prepared.observation,
        &SrcRef::New(SrcIn::manual(None)),
        "wrong date",
        env.user("alex"),
        &timing,
    )
    .await?;
    entry.commit().await?;
    correcting.await??;
    assert_eq!(current_ferritin(&env, alex).await?.len(), 1);
    assert_eq!(
        flag_of(&env, alex, "Ferritin").await?.as_deref(),
        Some("H"),
        "the result keeps the range of the old birth date"
    );
    Ok(())
}

/// Issue 523, the other order: a person corrects a stored result while a correction of the birth date
/// is under way. The entry waits for it, is judged on the corrected date, answers as usual and is saved
/// once.
#[tokio::test]
async fn an_entry_made_during_a_correction_is_judged_on_the_corrected_birth_date() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    let stored = store_ferritin(&env, alex).await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let mut correcting = env.pool().begin().await?;
    let holder = backend(&mut correcting).await?;
    correct_birth_date(&mut correcting, alex).await?;
    let typing = tokio::spawn(async move {
        let body = json!({"name": "Ferritin", "value": "60", "unit": "ng/mL", "effective_at": MOVED_TO,
                          "corrects": stored, "reason": "wrong date"});
        c.post("/api/profiles/alex/manual-observations", &body).await
    });
    let waited = waits_for(env.pool(), holder, &typing).await?;
    correcting.commit().await?;
    let r = typing.await??;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    assert!(waited.is_some(), "the entry did not wait for the correction");
    // before any re-derivation
    assert_eq!(
        flag_of(&env, alex, "Ferritin").await?.as_deref(),
        Some("H"),
        "judged on the birth date the correction replaced"
    );
    assert_eq!(current_ferritin(&env, alex).await?.len(), 1);
    let versions: i64 =
        sqlx::query_scalar("select count(*) from observation where profile_id = $1 and printed_name = 'Ferritin'")
            .bind(alex)
            .fetch_one(env.pool())
            .await?;
    assert_eq!(versions, 2, "the stored result and one correction of it");
    Ok(())
}

/// An import holds the profile `FOR NO KEY UPDATE` for its whole run; typing a result must not wait
/// for it (issue 523: the entry's lock is `FOR KEY SHARE` for this reason).
#[tokio::test]
async fn an_entry_does_not_wait_for_a_running_import() -> R {
    let env = Env::new(true).await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let mut import = env.pool().begin().await?;
    assert!(ownhealth_core::access::lock_profile_for_update(&mut import, env.profile("alex")).await?);
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        c.post(
            "/api/profiles/alex/manual-observations",
            &json!({"name": "Hemoglobin", "value": "13.0", "unit": "g/dL", "ref_text": "12.0 - 16.0",
                    "effective_at": "2026-05-12T09:00:00+02:00"}),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the entry waited for the import"))??;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    import.rollback().await?;
    Ok(())
}

/// Accepting a held result already locks the profile before it judges the result again, so a correction
/// waits for it too (issue 523). The accept is stopped at the item's own lock, before the judging.
#[tokio::test]
async fn a_correction_waits_for_an_accept_that_has_not_judged_yet() -> R {
    use ownhealth_core::observations::EffectiveTiming;
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    run_rederivations(&env).await?;
    let mut conn = env.pool().acquire().await?;
    let row = ownhealth_normalize::normalize_row(
        &mut conn,
        &ownhealth_normalize::RowIn {
            profile_id: alex,
            printed_name: "Ferritin",
            printed_value: "60",
            printed_unit: Some("ng/mL"),
            printed_range: Some("Children: 20 - 50; Adults: 30 - 80"),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339(MOVED_TO)?),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    let item: Uuid = sqlx::query_scalar(
        "insert into review_item (household_id, profile_id, kind, payload) values ($1, $2, 'candidate_row', $3) \
         returning id",
    )
    .bind(env.fam().household_id)
    .bind(alex)
    .bind(json!({"observation": row.observation, "src": {"kind": "manual", "profile_id": alex}}))
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    let mut c = env.as_user(env.user("alex")).await?;
    let mut gate = env.pool().begin().await?;
    let gate_pid = backend(&mut gate).await?;
    sqlx::query("select 1 from review_item where id = $1 for update")
        .bind(item)
        .execute(&mut *gate)
        .await?;
    let accepting = tokio::spawn(async move { c.post(&format!("/api/review/{item}/accept"), &json!({})).await });
    let accept_pid = waits_for(env.pool(), gate_pid, &accepting)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the accept did not reach the item's lock"))?;
    let correcting = correction(env.pool().clone(), alex);
    let waited = waits_for(env.pool(), accept_pid, &correcting).await?;
    gate.commit().await?;
    let r = accepting.await??;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    correcting.await??;
    assert!(
        waited.is_some(),
        "the accept judges without holding the profile against a correction"
    );
    assert_eq!(current_ferritin(&env, alex).await?.len(), 1);
    assert_eq!(flag_of(&env, alex, "Ferritin").await?.as_deref(), Some("H"));
    Ok(())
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
    // the household is called Rivera, so only the login's name follows the corrected name
    assert_eq!(
        args.as_deref(),
        Some("display_name=changed;birth_date=changed;account_name=changed")
    );
    assert_eq!(r.json["changed"], json!(["display_name", "birth_date", "account_name"]));
    // the household view gives the birth date of the profiles the caller manages, so a form can show it
    let hh = c.get("/api/household").await?.json;
    assert_eq!(household_profile(&hh, "alex")["birth_date"], "1979-05-15");
    assert_eq!(household_profile(&hh, "alex")["display_name"], "Alex Rivera Gómez");
    // the members list, the grants and the audit view name the login: it carries the corrected name too
    let me = hh["members"]
        .as_array()
        .and_then(|a| a.iter().find(|m| m["is_me"] == true))
        .cloned()
        .unwrap_or_default();
    assert_eq!(me["display_name"], "Alex Rivera Gómez");
    assert_eq!(household_name(&env).await?, "Rivera");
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
    // Sam is Lucía's guardian too: a guardian of an unclaimed profile manages it. A later date keeps her a
    // minor: a plain correction.
    let body =
        json!({"display_name": "Lucía Rivera", "birth_date": "2017-06-30", "sex_at_birth": "unknown", "country": "PT"});
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date", "sex_at_birth", "country"]));
    let now = person(&env, lucia).await?;
    assert_eq!(
        (now.birth_date, now.sex_at_birth.as_deref(), now.country.as_deref()),
        (date("2017-06-30"), Some("unknown"), Some("PT"))
    );
    let rows = changes(&env, lucia).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, Some(env.user("sam")));
    assert_eq!(
        rows[0].2.as_deref(),
        Some("birth_date=changed;sex_at_birth=female>unknown;country=ES>PT")
    );
    // the same values again change nothing and write no row
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!([]));
    assert_eq!(changes(&env, lucia).await?.len(), 1);
    // an adult's three optional fields clear, whether null or left out
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .put("/api/profiles/alex/identity", &json!({"display_name": "Alex Rivera"}))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date", "sex_at_birth", "country"]));
    let now = person(&env, env.profile("alex")).await?;
    assert_eq!((now.birth_date, now.sex_at_birth, now.country), (None, None, None));
    assert_eq!(
        changes(&env, env.profile("alex")).await?[0].2.as_deref(),
        Some("birth_date=changed;sex_at_birth=male>-;country=ES>-")
    );
    Ok(())
}

/// Seed one `genome_dataset` row on `profile`, optionally backed by a `document` row.
async fn seed_genome_dataset(env: &Env, profile: Uuid, status: &str, doc_status: Option<&str>) -> anyhow::Result<Uuid> {
    let mut c = env.pool().acquire().await?;
    let doc_id: Option<Uuid> = match doc_status {
        Some(ds) => {
            let sha: Vec<u8> = Uuid::new_v4().as_bytes().repeat(2);
            let id: Uuid = sqlx::query_scalar(
                "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, status)                  values ($1, $2, $3, 'application/json', 128, 'genomics', $4) returning id",
            )
            .bind(env.fam().household_id)
            .bind(profile)
            .bind(sha)
            .bind(ds)
            .fetch_one(&mut *c)
            .await?;
            Some(id)
        }
        None => None,
    };
    let mut s = SrcIn::new("genome_facts");
    s.profile_id = Some(profile);
    s.document_id = doc_id;
    s.import_ref = Some(format!("facts-{}", Uuid::new_v4().simple()));
    let sid = ensure_src(&mut c, &SrcRef::New(s), Some(profile)).await?;
    let sha: Vec<u8> = Uuid::new_v4().as_bytes().repeat(2);
    let id: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob,          owngenome_version, db_versions, status, src_id, document_id) values ($1, 'S1', 'wgs',          'ownhealth.genome-facts/v1', $2, $2, '1.4.2', '{}', $3, $4, $5) returning id",
    )
    .bind(profile)
    .bind(sha)
    .bind(status)
    .bind(&sid)
    .bind(doc_id)
    .fetch_one(&mut *c)
    .await?;
    Ok(id)
}

async fn seed_family_share(env: &Env, source: Uuid, target: Uuid, categories: &[&str]) -> R {
    let cats: Vec<String> = categories.iter().map(|s| (*s).to_string()).collect();
    sqlx::query(
        "insert into family_share (source_profile_id, target_profile_id, categories) values ($1, $2, $3)          on conflict (source_profile_id, target_profile_id) do update set categories = excluded.categories",
    )
    .bind(source)
    .bind(target)
    .bind(cats)
    .execute(env.pool())
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_minor_without_genome_data_can_have_her_birth_date_corrected_either_way() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let mut sam = env.as_user(env.user("sam")).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    // earlier: 200 with audit row
    let r = sam
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera", "birth_date": "2017-06-12", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date"]));
    assert_eq!(person(&env, lucia).await?.birth_date, date("2017-06-12"));
    assert_eq!(changes(&env, lucia).await?.len(), 1);
    // later: 200 with audit row
    let r = alex
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera", "birth_date": "2017-06-30", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date"]));
    assert_eq!(person(&env, lucia).await?.birth_date, date("2017-06-30"));
    assert_eq!(changes(&env, lucia).await?.len(), 2);
    // clear: 200 with audit row
    let r = sam
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera", "birth_date": null, "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date"]));
    assert_eq!(person(&env, lucia).await?.birth_date, None);
    assert_eq!(changes(&env, lucia).await?.len(), 3);
    // restore a minor date, then check retracted datasets and an incoming labs-only share do not freeze it
    let r = sam
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera", "birth_date": "2017-06-21", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    seed_genome_dataset(&env, lucia, "retracted", None).await?;
    seed_genome_dataset(&env, lucia, "current", Some("retracted")).await?;
    seed_family_share(&env, env.profile("sam"), lucia, &["labs"]).await?;
    let r = sam
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera", "birth_date": "2017-06-15", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(person(&env, lucia).await?.birth_date, date("2017-06-15"));
    assert_eq!(changes(&env, lucia).await?.len(), 5);
    Ok(())
}

#[tokio::test]
async fn once_a_profile_has_genome_data_minor_birth_dates_are_frozen_and_adults_cannot_become_minors() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let alex = env.profile("alex");
    seed_genome_dataset(&env, lucia, "current", Some("active")).await?;
    seed_genome_dataset(&env, alex, "current", Some("active")).await?;
    let lucia_before = person(&env, lucia).await?;
    let today = ownhealth_core::access::today();
    let adult_tomorrow = today
        .checked_sub_months(Months::new(18 * 12))
        .and_then(|d| d.checked_add_days(Days::new(1)))
        .map(|d| d.to_string());
    // minor with genome: earlier, later, adult, "18 tomorrow", null and omitted all get 409 minor
    for who in ["sam", "alex"] {
        let mut c = env.as_user(env.user(who)).await?;
        for birth in [
            json!(null),
            json!("2000-01-01"),
            json!("2008-06-21"),
            json!(adult_tomorrow),
            json!("2017-06-20"),
            json!("2017-06-30"),
        ] {
            let body =
                json!({"display_name": "Lucía Rivera", "birth_date": birth, "sex_at_birth": "female", "country": "ES"});
            let r = c.put("/api/profiles/lucia/identity", &body).await?;
            assert_eq!(
                (r.status, r.code()),
                (StatusCode::CONFLICT, "minor"),
                "{who} {birth} {}",
                r.json
            );
        }
        // left out is the same as null
        let r = c
            .put("/api/profiles/lucia/identity", &json!({"display_name": "Lucía Rivera"}))
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "minor"),
            "{who} {}",
            r.json
        );
    }
    assert_eq!(person(&env, lucia).await?, lucia_before);
    assert!(changes(&env, lucia).await?.is_empty());
    // the sensitive switches stay refused, as before the attempts
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam.put("/api/profiles/lucia/sensitive", &json!({"ui": true})).await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "minor"), "{}", r.json);
    // fixing her name while keeping the same birth date stays allowed
    let r = sam
        .put(
            "/api/profiles/lucia/identity",
            &json!({"display_name": "Lucía Rivera Ortega", "birth_date": "2017-06-21", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["display_name"]));
    // adult with genome: adult-to-adult stays allowed, adult-to-minor and clear get 409 minor
    let mut alex_c = env.as_user(env.user("alex")).await?;
    for adult_date in ["1979-05-13", "1979-05-15"] {
        let r = alex_c
            .put(
                "/api/profiles/alex/identity",
                &json!({"display_name": "Alex Rivera", "birth_date": adult_date, "sex_at_birth": "male", "country": "ES"}),
            )
            .await?;
        assert_eq!(r.status, StatusCode::OK, "{adult_date} {}", r.json);
        assert_eq!(r.json["changed"], json!(["birth_date"]));
    }
    let alex_before = person(&env, alex).await?;
    let alex_audits = changes(&env, alex).await?.len();
    for bad in [json!("2015-01-01"), json!("2019-05-14"), json!(null)] {
        let r = alex_c
            .put(
                "/api/profiles/alex/identity",
                &json!({"display_name": "Alex Rivera", "birth_date": bad, "sex_at_birth": "male", "country": "ES"}),
            )
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "minor"),
            "alex {bad} {}",
            r.json
        );
    }
    let r = alex_c
        .put("/api/profiles/alex/identity", &json!({"display_name": "Alex Rivera"}))
        .await?;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "minor"), "{}", r.json);
    assert_eq!(person(&env, alex).await?, alex_before);
    assert_eq!(changes(&env, alex).await?.len(), alex_audits);
    Ok(())
}

#[tokio::test]
async fn protected_family_sharing_freezes_birth_date_like_genome_data() -> R {
    // 1. Source of a family_share row: a minor's results never feed hints out, and an adult source
    // cannot be turned into a minor or cleared (adult-to-adult stays allowed).
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let sam = env.profile("sam");
    let alex = env.profile("alex");
    seed_family_share(&env, lucia, alex, &["labs"]).await?;
    seed_family_share(&env, sam, alex, &["labs"]).await?;
    let lucia_before = person(&env, lucia).await?;
    let mut sam_c = env.as_user(env.user("sam")).await?;
    for birth in [
        json!("2017-06-20"),
        json!("2017-06-30"),
        json!("2000-01-01"),
        json!(null),
    ] {
        let r = sam_c
            .put(
                "/api/profiles/lucia/identity",
                &json!({"display_name": "Lucía Rivera", "birth_date": birth, "sex_at_birth": "female", "country": "ES"}),
            )
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "minor"),
            "{birth} {}",
            r.json
        );
    }
    assert_eq!(person(&env, lucia).await?, lucia_before);
    assert!(changes(&env, lucia).await?.is_empty());
    let r = sam_c
        .put(
            "/api/profiles/sam/identity",
            &json!({"display_name": "Sam Rivera", "birth_date": "1981-02-03", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    for birth in [json!("2019-02-03"), json!(null)] {
        let r = sam_c
            .put(
                "/api/profiles/sam/identity",
                &json!({"display_name": "Sam Rivera", "birth_date": birth, "sex_at_birth": "female", "country": "ES"}),
            )
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "minor"),
            "sam {birth} {}",
            r.json
        );
    }
    assert_eq!(person(&env, sam).await?.birth_date, date("1981-02-03"));
    assert_eq!(changes(&env, sam).await?.len(), 1);
    // 2. Cascade target: a genetic finding never feeds a hint into a minor's profile.
    let env2 = Env::new(true).await?;
    let lucia2 = env2.profile("lucia");
    seed_family_share(&env2, env2.profile("alex"), lucia2, &["cascade"]).await?;
    let lucia2_before = person(&env2, lucia2).await?;
    let mut sam2 = env2.as_user(env2.user("sam")).await?;
    for birth in [
        json!("2017-06-20"),
        json!("2017-06-30"),
        json!("2000-01-01"),
        json!(null),
    ] {
        let r = sam2
            .put(
                "/api/profiles/lucia/identity",
                &json!({"display_name": "Lucía Rivera", "birth_date": birth, "sex_at_birth": "female", "country": "ES"}),
            )
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "minor"),
            "{birth} {}",
            r.json
        );
    }
    assert_eq!(person(&env2, lucia2).await?, lucia2_before);
    assert!(changes(&env2, lucia2).await?.is_empty());
    Ok(())
}

/// The grants on one profile: (user, role), owners first.
async fn grants(env: &Env, profile: Uuid) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(
        sqlx::query_as("select user_id, role from profile_grant where profile_id = $1 order by role desc, user_id")
            .bind(profile)
            .fetch_all(env.pool())
            .await?,
    )
}

#[tokio::test]
async fn a_child_of_age_keeps_her_birth_date_until_she_claims_her_profile() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    // Lucía is of age and nobody has claimed her profile yet: her claim ends both guardians' access.
    // A date that takes her age away, or makes her a minor again, would let them keep it.
    sqlx::query(
        "update profile set birth_date = '2006-01-01', genome_sensitive_ui = true, genome_sensitive_agents = true \
         where id = $1",
    )
    .bind(lucia)
    .execute(env.pool())
    .await?;
    let before = person(&env, lucia).await?;
    let today = ownhealth_core::access::today();
    let minor_today = today.checked_sub_months(Months::new(17 * 12)).map(|d| d.to_string());
    for who in ["sam", "alex"] {
        let mut c = env.as_user(env.user(who)).await?;
        for birth in [json!(null), json!("2015-01-01"), json!(minor_today)] {
            let body =
                json!({"display_name": "Lucía Rivera", "birth_date": birth, "sex_at_birth": "female", "country": "ES"});
            let r = c.put("/api/profiles/lucia/identity", &body).await?;
            assert_eq!(
                (r.status, r.code()),
                (StatusCode::CONFLICT, "of_age"),
                "{who} {birth} {}",
                r.json
            );
        }
        // left out is the same as null
        let r = c
            .put("/api/profiles/lucia/identity", &json!({"display_name": "Lucía Rivera"}))
            .await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::CONFLICT, "of_age"),
            "{who} {}",
            r.json
        );
    }
    assert_eq!(person(&env, lucia).await?, before);
    assert!(changes(&env, lucia).await?.is_empty());
    // another date that keeps her of age is a plain correction
    let mut sam = env.as_user(env.user("sam")).await?;
    let body =
        json!({"display_name": "Lucía Rivera", "birth_date": "2006-10-01", "sex_at_birth": "female", "country": "ES"});
    let r = sam.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["birth_date"]));
    // her claim then ends both guardians' access, writes each to her audit log and turns both switches off
    let mut tx = env.pool().begin().await?;
    let (her, _) = household::invite_member(
        &mut tx,
        env.fam().household_id,
        env.user("alex"),
        "Lucía Rivera",
        "es",
        Some(lucia),
    )
    .await?;
    household::claim_profile(&mut tx, lucia, her, Some(env.user("alex")), today).await?;
    tx.commit().await?;
    assert_eq!(grants(&env, lucia).await?, vec![(her, "owner".to_string())]);
    let switches: (bool, bool) =
        sqlx::query_as("select genome_sensitive_ui, genome_sensitive_agents from profile where id = $1")
            .bind(lucia)
            .fetch_one(env.pool())
            .await?;
    assert_eq!(switches, (false, false));
    let ended = env
        .scalar_i64(&format!(
            "select count(*) from audit_event where profile_id = '{lucia}' and action = 'grant_change' \
             and args_summary like 'majority;%'"
        ))
        .await?;
    assert_eq!(ended, 2);
    // once the profile is hers, no guardian is left to keep: she may clear her own birth date
    let mut own = env.as_user(her).await?;
    let r = own
        .put("/api/profiles/lucia/identity", &json!({"display_name": "Lucía Rivera"}))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(person(&env, lucia).await?.birth_date, None);
    Ok(())
}

#[tokio::test]
async fn a_household_named_after_its_founder_follows_the_corrected_name() -> R {
    let env = Env::new(true).await?;
    // setup names the household after the founder when no household name is typed
    sqlx::query("update household set name = 'Alex Rivera' where id = $1")
        .bind(env.fam().household_id)
        .execute(env.pool())
        .await?;
    let mut c = env.as_user(env.user("alex")).await?;
    let body =
        json!({"display_name": "Álex Rivera", "birth_date": "1979-05-14", "sex_at_birth": "male", "country": "ES"});
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(
        r.json["changed"],
        json!(["display_name", "account_name", "household_name"])
    );
    assert_eq!(household_name(&env).await?, "Álex Rivera");
    assert_eq!(login_name(&env, env.user("alex")).await?, "Álex Rivera");
    assert_eq!(
        changes(&env, env.profile("alex")).await?[0].2.as_deref(),
        Some("display_name=changed;account_name=changed;household_name=changed")
    );
    // a login with a name of its own keeps it
    sqlx::query("update app_user set display_name = 'Alex' where id = $1")
        .bind(env.user("alex"))
        .execute(env.pool())
        .await?;
    let body =
        json!({"display_name": "Alex Rivera", "birth_date": "1979-05-14", "sex_at_birth": "male", "country": "ES"});
    let r = c.put("/api/profiles/alex/identity", &body).await?;
    assert_eq!(
        r.json["changed"],
        json!(["display_name", "household_name"]),
        "{}",
        r.json
    );
    assert_eq!(login_name(&env, env.user("alex")).await?, "Alex");
    assert_eq!(household_name(&env).await?, "Alex Rivera");
    // a guardian's correction of a child's profile renames no login and no household
    let body = json!({"display_name": "Alex Rivera Ortega", "birth_date": "2017-06-21", "sex_at_birth": "female", "country": "ES"});
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.json["changed"], json!(["display_name"]), "{}", r.json);
    assert_eq!(login_name(&env, env.user("alex")).await?, "Alex");
    assert_eq!(household_name(&env).await?, "Alex Rivera");
    Ok(())
}

#[tokio::test]
async fn a_non_founder_cannot_rename_the_household() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    // Sam (partner, not the household founder) sets her own display name to the household name, then
    // renames herself again: her login follows, never the household.
    let r = sam
        .put(
            "/api/profiles/sam/identity",
            &json!({"display_name": "Rivera", "birth_date": "1981-02-02", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["display_name", "account_name"]));
    let r = sam
        .put(
            "/api/profiles/sam/identity",
            &json!({"display_name": "Sam Renamed Household", "birth_date": "1981-02-02", "sex_at_birth": "female", "country": "ES"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["display_name", "account_name"]));
    assert_eq!(household_name(&env).await?, "Rivera");
    assert_eq!(login_name(&env, env.user("sam")).await?, "Sam Renamed Household");
    let rows = changes(&env, env.profile("sam")).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].2.as_deref(), Some("display_name=changed;account_name=changed"));
    Ok(())
}

#[tokio::test]
async fn a_guardian_corrects_a_childs_profile() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let mut c = env.as_user(env.user("alex")).await?;
    let body = json!({"display_name": "Lucía Rivera Ortega", "birth_date": "2017-06-30", "sex_at_birth": "female", "country": "ES"});
    let r = c.put("/api/profiles/lucia/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let now = person(&env, lucia).await?;
    assert_eq!(
        (now.slug.as_str(), now.display_name.as_str(), now.birth_date),
        ("lucia", "Lucía Rivera Ortega", date("2017-06-30"))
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

/// True once another session of this database waits on a lock (bounded at 10 s).
async fn lock_wait(env: &Env) -> anyhow::Result<bool> {
    for _ in 0..200 {
        let waiting = env
            .scalar_i64(
                "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
            )
            .await?;
        if waiting > 0 {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Ok(false)
}

/// Two re-derivations of one profile take turns: the second reads the rows the first one stored, so a
/// flag the first gave on facts corrected since is judged again, and not skipped as replaced.
#[tokio::test]
async fn a_second_rederivation_reads_the_rows_the_first_one_stored() -> R {
    let env = Env::new(true).await?;
    let alex = env.profile("alex");
    let range = "Women: 12.0 - 16.0; Men: 13.5 - 17.5";
    store_result(&env, alex, "Hemoglobin", "13.0", "g/dL", range).await?;
    assert_eq!(flag_of(&env, alex, "Hemoglobin").await?.as_deref(), Some("L"));
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(alex)
        .execute(env.pool())
        .await?;
    let mut first = env.pool().begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut first, Some(alex), None).await?, 1);
    // the flag a run that read the earlier sex stores (rows are immutable: bypass the trigger)
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *first)
        .await?;
    sqlx::query(
        "update observation set interpretation = 'L' where profile_id = $1 and printed_name = 'Hemoglobin' \
         and status = 'current' and superseded_at is null",
    )
    .bind(alex)
    .execute(&mut *first)
    .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *first)
        .await?;
    let pool = env.pool().clone();
    let second = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let changed = ownhealth_normalize::rederive(&mut tx, Some(alex), None).await?;
        tx.commit().await?;
        anyhow::Ok(changed)
    });
    assert!(lock_wait(&env).await?, "the second run waits for the first");
    first.commit().await?;
    assert_eq!(second.await??, 1, "the second run skipped the row the first one stored");
    assert_eq!(flag_of(&env, alex, "Hemoglobin").await?.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn a_claim_that_lands_while_a_guardian_waits_ends_the_correction() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let before = person(&env, lucia).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            "/api/household/invites",
            &json!({"display_name": "Lucía Rivera", "claim_profile": "lucia"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
    let her: Uuid = r.json["user_id"].as_str().unwrap_or_default().parse()?;
    // Lucía's claim holds her row while Sam, her guardian, sends a correction
    let mut claim = env.pool().begin().await?;
    sqlx::query("update profile set user_id = $1 where id = $2 and user_id is null")
        .bind(her)
        .bind(lucia)
        .execute(&mut *claim)
        .await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let body =
        json!({"display_name": "Lucía Typo", "birth_date": "2017-06-30", "sex_at_birth": "female", "country": "ES"});
    let put = tokio::spawn(async move { sam.put("/api/profiles/lucia/identity", &body).await });
    assert!(lock_wait(&env).await?, "the correction never waited on the profile row");
    claim.commit().await?;
    // once she has claimed it, a guardian no longer manages her profile
    let r = put.await??;
    assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"), "{}", r.json);
    let after = person(&env, lucia).await?;
    assert_eq!(
        (after.display_name, after.birth_date),
        (before.display_name, before.birth_date)
    );
    assert_eq!(changes(&env, lucia).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn a_cascade_share_waits_for_a_birth_date_change_on_the_target() -> R {
    let env = Env::new(true).await?;
    let alex_id = env.profile("alex");
    let sam_id = env.profile("sam");
    // Sam has no genome data and no protected shares; Alex already shares `labs` with Sam
    // (the ON CONFLICT DO UPDATE path does not take an FK lock on `target_profile_id`).
    sqlx::query("delete from genome_dataset where profile_id = $1")
        .bind(sam_id)
        .execute(env.pool())
        .await?;
    sqlx::query("delete from family_share where source_profile_id = $1 or target_profile_id = $1")
        .bind(sam_id)
        .execute(env.pool())
        .await?;
    sqlx::query("insert into family_share (source_profile_id, target_profile_id, categories) values ($1, $2, $3)")
        .bind(alex_id)
        .bind(sam_id)
        .bind(&["labs"][..])
        .execute(env.pool())
        .await?;

    // 1. put_identity holds FOR UPDATE on Sam while moving Sam to a minor's birth date.
    //    A concurrent PUT /api/profiles/alex/family-shares adding `cascade` for Sam must wait
    //    on Sam's row lock, re-read Sam after commit, and refuse with 409 minor_target.
    let mut id_tx = env.pool().begin().await?;
    sqlx::query("select birth_date from profile where id = $1 for update")
        .bind(sam_id)
        .execute(&mut *id_tx)
        .await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let share_body = json!({"target": "sam", "categories": ["labs", "cascade"]});
    let put_share = tokio::spawn(async move { alex.put("/api/profiles/alex/family-shares", &share_body).await });
    assert!(
        lock_wait(&env).await?,
        "put_share with cascade never waited on the target profile row lock"
    );
    sqlx::query("update profile set birth_date = '2017-06-21' where id = $1")
        .bind(sam_id)
        .execute(&mut *id_tx)
        .await?;
    id_tx.commit().await?;
    let r = put_share.await??;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::CONFLICT, "minor_target"),
        "{}",
        r.json
    );
    let cats: Vec<String> = sqlx::query_scalar(
        "select categories from family_share where source_profile_id = $1 and target_profile_id = $2",
    )
    .bind(alex_id)
    .bind(sam_id)
    .fetch_one(env.pool())
    .await?;
    assert_eq!(cats, vec!["labs"]);

    // 2. Reverse order: restore Sam to an adult, hold FOR SHARE on Sam while adding `cascade`,
    //    and verify a concurrent PUT /api/profiles/sam/identity moving Sam to a minor waits and
    //    then refuses with 409 minor once the cascade share commits.
    sqlx::query("update profile set birth_date = '1981-04-12' where id = $1")
        .bind(sam_id)
        .execute(env.pool())
        .await?;
    let mut share_tx = env.pool().begin().await?;
    sqlx::query("select 1 from profile where id = $1 for share")
        .bind(sam_id)
        .execute(&mut *share_tx)
        .await?;
    sqlx::query("update family_share set categories = $3 where source_profile_id = $1 and target_profile_id = $2")
        .bind(alex_id)
        .bind(sam_id)
        .bind(&["labs", "cascade"][..])
        .execute(&mut *share_tx)
        .await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let id_body =
        json!({"display_name": "Sam Rivera", "birth_date": "2017-06-21", "sex_at_birth": "female", "country": "ES"});
    let put_id = tokio::spawn(async move { sam.put("/api/profiles/sam/identity", &id_body).await });
    assert!(
        lock_wait(&env).await?,
        "put_identity never waited on the target profile row lock"
    );
    share_tx.commit().await?;
    let r = put_id.await??;
    assert_eq!((r.status, r.code()), (StatusCode::CONFLICT, "minor"), "{}", r.json);
    assert_eq!(person(&env, sam_id).await?.birth_date, date("1981-04-12"));
    Ok(())
}

#[tokio::test]
async fn a_manager_can_mark_a_profile_deceased_without_changing_access_or_family_history() -> R {
    let env = Env::new(true).await?;
    let sam_id = env.profile("sam");
    let alex_id = env.profile("alex");
    let alex_user = env.user("alex");
    let sam_user = env.user("sam");

    // Seed a family_member row in Alex's history linked to Sam (deceased = false) and a family_share.
    let mut tx = env.pool().begin().await?;
    let mut mem = ownhealth_core::family::MemberIn::new(alex_id, "SPS");
    mem.display_name = Some("Sam Rivera".into());
    let src = SrcRef::New(SrcIn::manual(Some(alex_user)));
    let fm = ownhealth_core::family::add(&mut tx, &mem, &src, "person", None, Some(sam_id)).await?;
    tx.commit().await?;
    seed_family_share(&env, sam_id, alex_id, &["labs"]).await?;

    let grants_before = grants(&env, sam_id).await?;
    // Alex is a caregiver for Carmen and a viewer for Sam: cannot mark either deceased.
    let mut alex = env.as_user(alex_user).await?;
    for (slug, name) in [("carmen", "Carmen Ortega"), ("sam", "Sam Rivera")] {
        let r = alex
            .put(
                &format!("/api/profiles/{slug}/identity"),
                &json!({"display_name": name, "deceased": true}),
            )
            .await?;
        assert_eq!((r.status, r.code()), (StatusCode::FORBIDDEN, "forbidden"), "{}", r.json);
    }

    // Sam (owner, with fresh step-up) marks Sam deceased.
    let cur = person(&env, sam_id).await?;
    let base = |deceased: Option<bool>| {
        let mut obj = json!({
            "display_name": cur.display_name,
            "birth_date": cur.birth_date.map(|d| d.to_string()),
            "sex_at_birth": cur.sex_at_birth,
            "country": cur.country,
        });
        if let Some(d) = deceased {
            obj["deceased"] = json!(d);
        }
        obj
    };
    let mut sam = env.as_user(sam_user).await?;
    let body = base(Some(true));
    let r = sam.put("/api/profiles/sam/identity", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["deceased"]));

    // Household response exposes deceased = true.
    let hh = sam.get("/api/household").await?;
    assert_eq!(hh.status, StatusCode::OK);
    assert_eq!(household_profile(&hh.json, "sam")["deceased"], json!(true));

    // Omitting deceased leaves it true and writes no extra audit row when nothing else changed.
    let omit = base(None);
    let r = sam.put("/api/profiles/sam/identity", &omit).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!([]));
    let db_deceased: bool = sqlx::query_scalar("select deceased from profile where id = $1")
        .bind(sam_id)
        .fetch_one(env.pool())
        .await?;
    assert!(db_deceased);

    // Login, grants, family_share consent, and the linked family_member flag are untouched.
    let disabled: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select disabled_at from app_user where id = $1")
            .bind(sam_user)
            .fetch_one(env.pool())
            .await?;
    assert!(disabled.is_none());
    assert_eq!(grants(&env, sam_id).await?, grants_before);
    let share_cats: Vec<String> = sqlx::query_scalar(
        "select categories from family_share where source_profile_id = $1 and target_profile_id = $2",
    )
    .bind(sam_id)
    .bind(alex_id)
    .fetch_one(env.pool())
    .await?;
    assert_eq!(share_cats, vec!["labs".to_string()]);
    let fm_deceased: bool = sqlx::query_scalar("select deceased from family_member where id = $1")
        .bind(fm.id)
        .fetch_one(env.pool())
        .await?;
    assert!(!fm_deceased);

    // Clearing deceased works and is audited.
    let clear = base(Some(false));
    let r = sam.put("/api/profiles/sam/identity", &clear).await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["changed"], json!(["deceased"]));

    let rows = changes(&env, sam_id).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].2.as_deref(), Some("deceased=false>true"));
    assert_eq!(rows[1].2.as_deref(), Some("deceased=true>false"));
    Ok(())
}
