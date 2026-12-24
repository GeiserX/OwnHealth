//! Closing a login beside another request that touches the same rows: both finish, and neither ends as
//! PostgreSQL's deadlock error (40P01), which a person sees as "Internal error". Each test holds one row
//! in a third transaction so the two meet at the same place every time.

#[path = "auth_support.rs"]
mod support;

use axum::http::{Method, StatusCode};
use ownhealth_auth::testing::SoftKey;
use ownhealth_auth::{household, oauth};
use ownhealth_core::access::{create_user, set_grant};
use ownhealth_core::family::{self, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use support::{Env, Resp};
use tokio::task::JoinHandle;
use uuid::Uuid;

type R = anyhow::Result<()>;

const CLIENT: &str = "https://agent.example/oauth/client.json";
const RESOURCE: &str = "https://testserver/mcp";
const REFRESH: &str = "synthetic-refresh-token";
const CODE: &str = "synthetic-code";
const CALLBACK: &str = "https://agent.example/cb";

/// A login of Alex's household with no grant, so nothing refuses its closure.
async fn marta(env: &Env) -> anyhow::Result<Uuid> {
    let mut c = env.pool().acquire().await?;
    Ok(create_user(&mut c, env.fam().household_id, "Marta Rivera", "es", None).await?)
}

/// A profile without a login, managed by another new login.
async fn teo(env: &Env) -> anyhow::Result<Uuid> {
    let mut c = env.pool().acquire().await?;
    let ana = create_user(&mut c, env.fam().household_id, "Ana Rivera", "es", None).await?;
    let new = household::RelativeIn {
        household_id: env.fam().household_id,
        created_by: ana,
        display_name: "Teo Rivera",
        role: "guardian",
        relationship: Some("child"),
        ..Default::default()
    };
    let (id, _) = household::add_relative(&mut c, &new)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    Ok(id)
}

/// A token of `user` that names `profile`, on which they hold no grant (it was removed after the token was
/// made). With `consent`, an app's access token with its refresh token.
async fn token(c: &mut PgConnection, user: Uuid, profile: Uuid, consent: bool) -> anyhow::Result<Option<Uuid>> {
    if !consent {
        sqlx::query(
            "insert into api_token (user_id, label, prefix, secret_sha256, scopes, profile_ids, expires_at) \
             values ($1, 'Synthetic', 'oh_pat_synthet1', sha256('synthetic'), '{read:summary}', array[$2], \
             now() + interval '1 day')",
        )
        .bind(user)
        .bind(profile)
        .execute(c)
        .await?;
        return Ok(None);
    }
    sqlx::query(
        "insert into oauth_client (client_id, client_name, redirect_uris, document, expires_at) \
         values ($1, 'Agente de prueba', '{https://agent.example/cb}', '{}', now() + interval '1 hour')",
    )
    .bind(CLIENT)
    .execute(&mut *c)
    .await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into oauth_consent (user_id, client_id, scopes, profile_ids, expires_at) \
         values ($1, $2, '{read:summary}', array[$3], now() + interval '1 day') returning id",
    )
    .bind(user)
    .bind(CLIENT)
    .bind(profile)
    .fetch_one(&mut *c)
    .await?;
    let access: Uuid = sqlx::query_scalar(
        "insert into api_token (user_id, label, prefix, secret_sha256, scopes, profile_ids, expires_at, kind, \
         audience, oauth_client_id, consent_id) values ($1, 'Synthetic', 'oh_at_synthet1', sha256('synthetic'), \
         '{read:summary}', array[$2], now() + interval '1 hour', 'oauth', $3, $4, $5) returning id",
    )
    .bind(user)
    .bind(profile)
    .bind(RESOURCE)
    .bind(CLIENT)
    .bind(id)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into oauth_refresh_token (consent_id, secret_sha256, access_token_id, expires_at) \
         values ($1, $2, $3, now() + interval '1 day')",
    )
    .bind(id)
    .bind(ownhealth_auth::sha256(REFRESH))
    .bind(access)
    .execute(&mut *c)
    .await?;
    Ok(Some(id))
}

fn close_login(pool: &PgPool, user: Uuid) -> JoinHandle<anyhow::Result<()>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        household::delete_account(&mut tx, user)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        tx.commit().await?;
        Ok(())
    })
}

fn delete_profile(pool: &PgPool, profile: Uuid) -> JoinHandle<anyhow::Result<()>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        household::delete_profile(&mut tx, profile)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        tx.commit().await?;
        Ok(())
    })
}

/// What `POST /oauth/token` does with a refresh token: true when it answered new tokens.
fn refresh(pool: &PgPool) -> JoinHandle<anyhow::Result<bool>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let answer = oauth::refresh(&mut tx, REFRESH, CLIENT, None, RESOURCE).await?;
        tx.commit().await?;
        Ok(answer.is_ok())
    })
}

/// What `POST /oauth/token` does with an authorization code: true when it answered tokens.
fn exchange(pool: &PgPool) -> JoinHandle<anyhow::Result<bool>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let answer = oauth::exchange_code(&mut tx, CODE, CLIENT, CALLBACK, &verifier(), None, RESOURCE).await?;
        tx.commit().await?;
        Ok(answer.is_ok())
    })
}

fn verifier() -> String {
    "v".repeat(43)
}

/// A consent of `user` whose default profile is `profile`, with a code and a refresh token but no live
/// access token: the next grant stores a new one, which points at the profile.
async fn consent_without_a_token(pool: &PgPool, user: Uuid, profile: Uuid) -> anyhow::Result<Uuid> {
    let mut c = pool.acquire().await?;
    let id = token(&mut c, user, profile, true)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no consent"))?;
    sqlx::query("delete from api_token where consent_id = $1")
        .bind(id)
        .execute(&mut *c)
        .await?;
    sqlx::query("update oauth_consent set default_profile = $2 where id = $1")
        .bind(id)
        .bind(profile)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "insert into oauth_code (code_sha256, consent_id, client_id, redirect_uri, code_challenge, resource, scopes, \
         expires_at) values ($1, $2, $3, $4, $5, $6, '{read:summary}', now() + interval '10 minutes')",
    )
    .bind(ownhealth_auth::sha256(CODE))
    .bind(id)
    .bind(CLIENT)
    .bind(CALLBACK)
    .bind(oauth::pkce_s256(&verifier()))
    .bind(RESOURCE)
    .execute(&mut *c)
    .await?;
    Ok(id)
}

/// Wait until `n` backends of this database wait for a lock. `task` ending first is a failure: it never met
/// the row this test holds.
async fn waiting<T>(pool: &PgPool, n: i64, task: &JoinHandle<T>) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let now: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(pool)
            .await?;
            if now >= n {
                return Ok(());
            }
            anyhow::ensure!(!task.is_finished(), "the request ended before it waited for a lock");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("fewer than {n} backends waited within 30 s"))??;
    Ok(())
}

/// Confirming it is you takes the challenge, then the passkey.
#[tokio::test]
async fn a_passkey_step_up_and_a_closure_both_finish() -> R {
    let env = Env::new(true).await?;
    let marta = marta(&env).await?;
    let pool = env.pool().clone();
    let mut key = SoftKey::default();
    let mut fresh = env.as_user(marta).await?;
    let opts = fresh.post0("/api/auth/passkeys/begin").await?.json;
    let r = fresh
        .post(
            "/api/auth/passkeys/finish",
            &json!({"credential": key.create(&opts, None)}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let mut stale = env.stale(marta).await?;
    let begin = stale.post0("/api/auth/step-up/begin").await?.json;
    let body = json!({"credential": key.get(&begin["options"], None, None)});
    // the closure stops at a recovery code
    let mut busy = pool.begin().await?;
    sqlx::query("insert into recovery_code (user_id, code_sha256) values ($1, sha256('synthetic'))")
        .bind(marta)
        .execute(&pool)
        .await?;
    sqlx::query("select 1 from recovery_code where user_id = $1 for update")
        .bind(marta)
        .execute(&mut *busy)
        .await?;
    let closing = close_login(&pool, marta);
    waiting(&pool, 1, &closing).await?;
    let confirming = tokio::spawn(async move { stale.post("/api/auth/step-up/finish", &body).await });
    waiting(&pool, 2, &confirming).await?;
    busy.commit().await?;
    let (closed, confirmed) = (closing.await?, confirming.await??);
    assert!(
        closed.is_ok() && !confirmed.status.is_server_error(),
        "closure {closed:?}, step-up {} {}",
        confirmed.status,
        confirmed.json
    );
    Ok(())
}

/// An app that renews its tokens takes the refresh token and the consent, then the access token.
#[tokio::test]
async fn a_token_refresh_and_a_closure_both_finish() -> R {
    let env = Env::new(true).await?;
    let (marta, teo) = (marta(&env).await?, teo(&env).await?);
    let pool = env.pool().clone();
    let consent = token(&mut *pool.acquire().await?, marta, teo, true).await?;
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from oauth_consent where id = $1 for update")
        .bind(consent)
        .execute(&mut *busy)
        .await?;
    let refreshing = refresh(&pool);
    waiting(&pool, 1, &refreshing).await?;
    let closing = close_login(&pool, marta);
    waiting(&pool, 2, &closing).await?;
    busy.commit().await?;
    let (refreshed, closed) = (refreshing.await?, closing.await?);
    assert!(
        refreshed.is_ok() && closed.is_ok(),
        "refresh {refreshed:?}, closure {closed:?}"
    );
    let live: i64 = sqlx::query_scalar("select count(*) from api_token where user_id = $1")
        .bind(marta)
        .fetch_one(&pool)
        .await?;
    assert_eq!(live, 0, "no token outlives the login");
    let open: i64 = sqlx::query_scalar("select count(*) from oauth_consent where user_id = $1 and revoked_at is null")
        .bind(marta)
        .fetch_one(&pool)
        .await?;
    assert_eq!(open, 0, "no consent outlives the login");
    Ok(())
}

/// The same refresh beside the deletion of a profile the token names: it takes the consents, then the tokens.
#[tokio::test]
async fn a_token_refresh_and_a_profile_deletion_both_finish() -> R {
    let env = Env::new(true).await?;
    let (marta, teo) = (marta(&env).await?, teo(&env).await?);
    let pool = env.pool().clone();
    let consent = token(&mut *pool.acquire().await?, marta, teo, true).await?;
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from oauth_consent where id = $1 for update")
        .bind(consent)
        .execute(&mut *busy)
        .await?;
    let refreshing = refresh(&pool);
    waiting(&pool, 1, &refreshing).await?;
    let deleting = delete_profile(&pool, teo);
    waiting(&pool, 2, &deleting).await?;
    busy.commit().await?;
    let (refreshed, deleted) = (refreshing.await?, deleting.await?);
    assert!(
        refreshed.is_ok() && deleted.is_ok(),
        "refresh {refreshed:?}, deletion {deleted:?}"
    );
    Ok(())
}

/// An app that gets its first token beside the deletion of the profile it was given.
#[tokio::test]
async fn a_code_exchange_and_a_profile_deletion_both_finish() -> R {
    new_token_beside_a_deletion(exchange, false).await
}

/// The same with a refresh that finds no live access token to renew.
#[tokio::test]
async fn a_refresh_that_stores_a_new_token_and_a_profile_deletion_both_finish() -> R {
    new_token_beside_a_deletion(refresh, false).await
}

/// With another profile left, the app starts again after the deletion and gets its token for that one.
#[tokio::test]
async fn a_code_exchange_gets_its_token_after_the_deletion_of_its_default_profile() -> R {
    new_token_beside_a_deletion(exchange, true).await
}

async fn new_token_beside_a_deletion(ask: fn(&PgPool) -> JoinHandle<anyhow::Result<bool>>, another: bool) -> R {
    let env = Env::new(true).await?;
    let (marta, teo) = (marta(&env).await?, teo(&env).await?);
    let pool = env.pool().clone();
    let consent = consent_without_a_token(&pool, marta, teo).await?;
    if another {
        sqlx::query("update oauth_consent set profile_ids = profile_ids || $2 where id = $1")
            .bind(consent)
            .bind(env.profile("sam"))
            .execute(&pool)
            .await?;
    }
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from oauth_consent where id = $1 for update")
        .bind(consent)
        .execute(&mut *busy)
        .await?;
    let asking = ask(&pool);
    waiting(&pool, 1, &asking).await?;
    let deleting = delete_profile(&pool, teo);
    waiting(&pool, 2, &deleting).await?;
    busy.commit().await?;
    let (answered, deleted) = (asking.await?, deleting.await?);
    assert!(
        matches!(answered, Ok(ok) if ok == another) && deleted.is_ok(),
        "new token {answered:?}, deletion {deleted:?}"
    );
    let live: i64 = sqlx::query_scalar("select count(*) from api_token where consent_id = $1 and revoked_at is null")
        .bind(consent)
        .fetch_one(&pool)
        .await?;
    assert_eq!(live, i64::from(another), "no token outlives its only profile");
    Ok(())
}

/// An app that asks for its first token while the login closes, for the login's own profile: the closure
/// changes that profile's key late, after it took the consent, so the app must not hold the key by then.
#[tokio::test]
async fn a_code_exchange_and_the_closure_of_its_own_profiles_login_both_finish() -> R {
    let env = Env::new(true).await?;
    let (alex, sam) = (env.user("alex"), env.user("sam"));
    let pool = env.pool().clone();
    let own = env.profile("sam");
    set_grant(
        &mut *pool.acquire().await?,
        alex,
        own,
        "guardian",
        None,
        Some(sam),
        None,
    )
    .await?;
    consent_without_a_token(&pool, sam, own).await?;
    // the closure stops at the account, after the consents
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from app_user where id = $1 for share")
        .bind(sam)
        .execute(&mut *busy)
        .await?;
    let closing = close_login(&pool, sam);
    waiting(&pool, 1, &closing).await?;
    let asking = exchange(&pool);
    waiting(&pool, 2, &asking).await?;
    busy.commit().await?;
    let (closed, answered) = (closing.await?, asking.await?);
    assert!(
        closed.is_ok() && matches!(answered, Ok(false)),
        "closure {closed:?}, new token {answered:?}"
    );
    Ok(())
}

/// Three at once. Sam's closure holds Sam's tokens and then needs the key of Sam's own profile. The deletion
/// of Teo's profile holds the consent of Alex's app and waits for Sam's token. That app's default is Sam's
/// profile, so it must not hold the profile's key while it waits for its consent.
#[tokio::test]
async fn a_code_exchange_beside_a_deletion_and_another_logins_closure_finishes() -> R {
    let env = Env::new(true).await?;
    let (alex, sam) = (env.user("alex"), env.user("sam"));
    let (own, teo) = (env.profile("sam"), teo(&env).await?);
    let pool = env.pool().clone();
    set_grant(
        &mut *pool.acquire().await?,
        alex,
        own,
        "guardian",
        None,
        Some(sam),
        None,
    )
    .await?;
    let consent = consent_without_a_token(&pool, alex, own).await?;
    sqlx::query("update oauth_consent set profile_ids = array[$2, $3] where id = $1")
        .bind(consent)
        .bind(own)
        .bind(teo)
        .execute(&pool)
        .await?;
    token(&mut *pool.acquire().await?, sam, teo, false).await?;
    // the closure stops at the account, after its tokens
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from app_user where id = $1 for share")
        .bind(sam)
        .execute(&mut *busy)
        .await?;
    let closing = close_login(&pool, sam);
    waiting(&pool, 1, &closing).await?;
    let deleting = delete_profile(&pool, teo);
    waiting(&pool, 2, &deleting).await?;
    let asking = exchange(&pool);
    waiting(&pool, 3, &asking).await?;
    busy.commit().await?;
    let (closed, deleted, answered) = (closing.await?, deleting.await?, asking.await?);
    assert!(
        closed.is_ok() && deleted.is_ok() && matches!(answered, Ok(true)),
        "closure {closed:?}, deletion {deleted:?}, new token {answered:?}"
    );
    Ok(())
}

/// Deleting a profile takes the tokens that name it, then the relatives it shares. The closing login made
/// one of those relatives and has such a token, but no longer a grant on the profile.
#[tokio::test]
async fn a_profile_deletion_and_a_closure_with_a_token_for_it_both_finish() -> R {
    let env = Env::new(true).await?;
    let (marta, teo) = (marta(&env).await?, teo(&env).await?);
    let pool = env.pool().clone();
    let mut c = pool.acquire().await?;
    token(&mut c, marta, teo, false).await?;
    let mut relative = MemberIn::new(teo, "GGRFTH");
    relative.deceased = true;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(teo),
        ..SrcIn::manual(Some(marta))
    });
    let mut tx = pool.begin().await?;
    family::ancestors::create(&mut tx, &relative, &src, "person", Some(marta)).await?;
    tx.commit().await?;
    // the deletion stops at a document of the profile
    let document: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, title, mime, size_bytes, doc_type) \
         values ($1, $2, sha256('synthetic'), 'a.pdf', 'a', 'application/pdf', 10, 'other') returning id",
    )
    .bind(env.fam().household_id)
    .bind(teo)
    .fetch_one(&mut *c)
    .await?;
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from document where id = $1 for update")
        .bind(document)
        .execute(&mut *busy)
        .await?;
    let deleting = delete_profile(&pool, teo);
    waiting(&pool, 1, &deleting).await?;
    let closing = close_login(&pool, marta);
    waiting(&pool, 2, &closing).await?;
    busy.commit().await?;
    let (deleted, closed) = (deleting.await?, closing.await?);
    assert!(
        deleted.is_ok() && closed.is_ok(),
        "deletion {deleted:?}, closure {closed:?}"
    );
    Ok(())
}

/// A login with two tokens for the profile, the later id stored first: both sides take them in id order.
#[tokio::test]
async fn a_profile_deletion_and_a_closure_with_two_tokens_for_it_both_finish() -> R {
    let env = Env::new(true).await?;
    let (marta, teo) = (marta(&env).await?, teo(&env).await?);
    let pool = env.pool().clone();
    let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
    ids.sort();
    for (i, id) in ids.iter().rev().enumerate() {
        sqlx::query(
            "insert into api_token (id, user_id, label, prefix, secret_sha256, scopes, profile_ids, expires_at) \
             values ($1, $2, 'Synthetic', $3, sha256(convert_to($3, 'UTF8')), '{read:summary}', array[$4], \
             now() + interval '1 day')",
        )
        .bind(id)
        .bind(marta)
        .bind(format!("oh_pat_synthet{i}"))
        .bind(teo)
        .execute(&pool)
        .await?;
    }
    let mut busy = pool.begin().await?;
    sqlx::query("select 1 from api_token where id = $1 for update")
        .bind(ids[0])
        .execute(&mut *busy)
        .await?;
    let deleting = delete_profile(&pool, teo);
    waiting(&pool, 1, &deleting).await?;
    let closing = close_login(&pool, marta);
    waiting(&pool, 2, &closing).await?;
    busy.commit().await?;
    let (deleted, closed) = (deleting.await?, closing.await?);
    assert!(
        deleted.is_ok() && closed.is_ok(),
        "deletion {deleted:?}, closure {closed:?}"
    );
    Ok(())
}

/// Sharing a relative with a person who may edit it, as `POST .../share` does: the link takes the person's
/// profile before the relative, so a closure of that person waits there and holds nothing the editor needs.
#[tokio::test]
async fn a_relative_shared_with_an_editor_and_their_closure_both_finish() -> R {
    let env = Env::new(true).await?;
    let (alex, sam) = (env.user("alex"), env.user("sam"));
    let pool = env.pool().clone();
    let mut c = pool.acquire().await?;
    set_grant(&mut c, alex, env.profile("sam"), "guardian", None, Some(sam), None).await?;
    sqlx::query("update app_user set oidc_subject = 'synthetic-subject' where id = $1")
        .bind(sam)
        .execute(&mut *c)
        .await?;
    let src = |profile| {
        SrcRef::New(SrcIn {
            profile_id: Some(profile),
            ..SrcIn::manual(Some(alex))
        })
    };
    let mut relative = MemberIn::new(env.profile("alex"), "GGRFTH");
    relative.deceased = true;
    let mut tx = pool.begin().await?;
    let made = family::ancestors::create(&mut tx, &relative, &src(env.profile("alex")), "person", Some(alex)).await?;
    let row = family::get(&mut tx, made.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no relative"))?;
    let ancestor = row.ancestor_id.ok_or_else(|| anyhow::anyhow!("not shared"))?;
    tx.commit().await?;
    let mut sharing = pool.begin().await?;
    let to = env.profile("sam");
    family::ancestors::link_descendant(&mut sharing, &row, to, "GGRFTH", false, alex, &src(to)).await?;
    let closing = close_login(&pool, sam);
    waiting(&pool, 1, &closing).await?;
    let shared = family::ancestors::set_editor(&mut sharing, ancestor, alex, to, true).await;
    sharing.commit().await?;
    let closed = closing.await?;
    assert!(shared.is_ok() && closed.is_ok(), "share {shared:?}, closure {closed:?}");
    Ok(())
}

/// A one-pixel picture, for a label photo.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x3A, 0x7E, 0x9B, 0x55, 0x00, 0x00, 0x00, 0x0A, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x68, 0x00, 0x00, 0x00, 0x82, 0x00, 0x81, 0x77, 0xCD, 0x72, 0xB6, 0x00, 0x00,
    0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// What a person does to a saved record of their own profile.
enum Change {
    Correct(Value),
    LabelPhoto,
}

/// Save `record` under `path` of Alex's profile, and start `change` on it when the answer is polled.
async fn change_of(
    env: &Env,
    path: &str,
    record: Value,
    change: Change,
) -> anyhow::Result<impl Future<Output = anyhow::Result<Resp>> + use<>> {
    let mut client = env.as_user(env.user("alex")).await?;
    let base = format!("/api/profiles/alex/{path}");
    let made = client.post(&base, &record).await?;
    anyhow::ensure!(made.status == StatusCode::CREATED, "{}", made.json);
    let id = made.json["id"].as_str().unwrap_or_default().to_string();
    Ok(async move {
        match change {
            Change::Correct(body) => client.post(&format!("{base}/{id}/correct"), &body).await,
            Change::LabelPhoto => {
                let mut body =
                    b"--synthetic\r\nContent-Disposition: form-data; name=\"file\"; filename=\"label.png\"\r\n\
                                 Content-Type: application/octet-stream\r\n\r\n"
                        .to_vec();
                body.extend_from_slice(PNG);
                body.extend_from_slice(b"\r\n--synthetic--\r\n");
                let kind = "multipart/form-data; boundary=synthetic";
                client
                    .send_raw(Method::POST, &format!("{base}/{id}/label"), body, kind)
                    .await
            }
        }
    })
}

/// A change holds the record when it stores its first new row, which refers to the profile. A deletion holds
/// the profile when it reaches the record. The change comes first here, so both finish.
async fn a_change_beside_a_deletion(path: &str, record: Value, change: Change) -> R {
    let env = Env::new(true).await?;
    let pool = env.pool().clone();
    let change = change_of(&env, path, record, change).await?;
    // new sources and documents wait here, so the change stops with the record in its hands
    let mut busy = pool.begin().await?;
    sqlx::query("lock table src, document in share mode")
        .execute(&mut *busy)
        .await?;
    let changing = tokio::spawn(change);
    waiting(&pool, 1, &changing).await?;
    let deleting = delete_profile(&pool, env.profile("alex"));
    waiting(&pool, 2, &deleting).await?;
    busy.commit().await?;
    let (changed, deleted) = (changing.await??, deleting.await?);
    assert!(
        changed.status == StatusCode::CREATED && deleted.is_ok(),
        "{path}: {} {}, deletion {deleted:?}",
        changed.status,
        changed.json
    );
    Ok(())
}

fn pregnancy() -> Value {
    json!({"start_on": "2026-03-01", "start_precision": "month", "estimated_due_on": "2026-12-05",
           "dating_source": "lmp"})
}

fn medicine(name: &str) -> Value {
    json!({"kind": "supplement", "name": name, "strength": "2000 IU", "started": "2026-01-10"})
}

/// Issue 608: a correction in the Health log.
#[tokio::test]
async fn a_health_log_correction_and_a_profile_deletion_both_finish() -> R {
    let change = Change::Correct(json!({"ended_on": "2026-11-30", "outcome": "live_birth"}));
    a_change_beside_a_deletion("pregnancy-episodes", pregnancy(), change).await
}

/// The same for a clinical record.
#[tokio::test]
async fn a_record_correction_and_a_profile_deletion_both_finish() -> R {
    let change = Change::Correct(medicine("Vitamin D3 drops"));
    a_change_beside_a_deletion("records/medication", medicine("Vitamin D3"), change).await
}

/// The same for an appointment.
#[tokio::test]
async fn an_appointment_correction_and_a_profile_deletion_both_finish() -> R {
    let visit = |title: &str| json!({"title": title, "starts_at": "2026-02-12T10:30:00+01:00"});
    let mut renamed = visit("Second review");
    renamed["reason"] = json!("renamed");
    a_change_beside_a_deletion("appointments", visit("Review"), Change::Correct(renamed)).await
}

/// The same for a supplement plan.
#[tokio::test]
async fn a_supplement_plan_correction_and_a_profile_deletion_both_finish() -> R {
    let plan = |dose: &str| json!({"name": "Omega-3", "decision": "planned", "dose_text": dose});
    let mut doubled = plan("2000 mg");
    doubled["reason"] = json!("a higher dose");
    a_change_beside_a_deletion("supplement-plans", plan("1000 mg"), Change::Correct(doubled)).await
}

/// The same for the photo of a medicine's label.
#[tokio::test]
async fn a_label_photo_and_a_profile_deletion_both_finish() -> R {
    a_change_beside_a_deletion("records/medication", medicine("Vitamin D3"), Change::LabelPhoto).await
}

/// The other way round: the deletion comes first, and the correction finds no record.
#[tokio::test]
async fn a_health_log_correction_after_a_profile_deletion_finds_no_record() -> R {
    let env = Env::new(true).await?;
    let pool = env.pool().clone();
    let change = Change::Correct(json!({"ended_on": "2026-11-30", "outcome": "live_birth"}));
    let change = change_of(&env, "pregnancy-episodes", pregnancy(), change).await?;
    // the deletion holds the profile and waits to delete its sources
    let mut busy = pool.begin().await?;
    sqlx::query("lock table src in share mode").execute(&mut *busy).await?;
    let deleting = delete_profile(&pool, env.profile("alex"));
    waiting(&pool, 1, &deleting).await?;
    let changing = tokio::spawn(change);
    waiting(&pool, 2, &changing).await?;
    busy.commit().await?;
    let (deleted, changed) = (deleting.await?, changing.await??);
    assert!(deleted.is_ok(), "{deleted:?}");
    assert_eq!(changed.status, StatusCode::NOT_FOUND, "{}", changed.json);
    Ok(())
}
