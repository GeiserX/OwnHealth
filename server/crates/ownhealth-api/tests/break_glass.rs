//! Break-glass, server side (migration 1260): a contact the owner named asks for emergency access, the
//! owner's calendar feed carries the request at once, and access opens once the delay has passed and
//! that feed has served the request. Each test runs on its own throwaway database as the synthetic
//! Rivera family: Alex owns `alex`, Sam holds a viewer grant on it, and Carmen Ortega (a login of the
//! household made here) holds no grant on it.

#[path = "auth_support.rs"]
mod support;

#[path = "break_glass/get_routes.rs"]
mod get_routes;

use chrono::{DateTime, Duration, Utc};
use icalendar::{Calendar, CalendarComponent, CalendarDateTime, Component, DatePerhapsTime};
use ownhealth_core::access::{create_user, set_grant};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::break_glass::settle;
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{ReviewItemIn, create_item};
use serde_json::{Value, json};
use support::{Client, Env, Resp};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Bg {
    env: Env,
    alex: Client,
    feed: String,
    carmen_id: Uuid,
}

/// The family, Carmen's login, and a calendar feed Alex made on his own profile.
async fn setup() -> anyhow::Result<Bg> {
    let mut env = Env::new(true).await?;
    // sharing on, so a share link is refused for who asks, not because the instance shares nothing
    env.settings.share_url = Some("https://share.rivera.example".into());
    let carmen_id = {
        let mut c = env.pool().acquire().await?;
        let id = create_user(&mut c, env.fam().household_id, "Carmen Ortega", "es", None).await?;
        set_grant(&mut c, id, env.profile("carmen"), "owner", None, None, None).await?;
        id
    };
    let mut alex = env.as_user(env.user("alex")).await?;
    let made = alex.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    let feed = made.json["path"].as_str().unwrap_or_default().to_string();
    Ok(Bg {
        env,
        alex,
        feed,
        carmen_id,
    })
}

impl Bg {
    fn alex_id(&self) -> Uuid {
        self.env.profile("alex")
    }

    async fn carmen(&self) -> anyhow::Result<Client> {
        self.env.as_user(self.carmen_id).await
    }

    async fn sam(&self) -> anyhow::Result<Client> {
        self.env.as_user(self.env.user("sam")).await
    }

    /// Alex names `user` with these settings.
    async fn name(&mut self, user: Uuid, body: Value) -> anyhow::Result<Resp> {
        self.alex
            .put(&format!("/api/profiles/alex/break-glass/contacts/{user}"), &body)
            .await
    }

    /// `who` asks for access to Alex's profile; the new request's id.
    async fn ask(&self, who: &mut Client) -> anyhow::Result<Uuid> {
        let r = who
            .post(
                "/api/break-glass/requests",
                &json!({"profile": self.alex_id(), "reason": "En el hospital"}),
            )
            .await?;
        assert_eq!(r.status, 201, "{:?}", r.json);
        Ok(r.json["id"].as_str().unwrap_or_default().parse()?)
    }

    /// A calendar app fetches Alex's feed.
    async fn fetch_feed(&self) -> anyhow::Result<String> {
        let r = self.env.anon().get(&self.feed).await?;
        assert_eq!(r.status, 200);
        Ok(String::from_utf8(r.bytes)?)
    }

    async fn request(
        &self,
        id: Uuid,
    ) -> anyhow::Result<(String, DateTime<Utc>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
        Ok(sqlx::query_as(
            "select status, activates_at, activated_at, expires_at from break_glass_request where id = $1",
        )
        .bind(id)
        .fetch_one(self.env.pool())
        .await?)
    }

    async fn settle_at(&self, at: DateTime<Utc>) -> anyhow::Result<ownhealth_core::break_glass::Settled> {
        let mut c = self.env.pool().acquire().await?;
        Ok(settle(&mut c, Some(at)).await?)
    }

    /// Whether `who` can read Alex's status page now.
    async fn reads(&self, who: &mut Client) -> anyhow::Result<bool> {
        let r = who.get("/api/profiles/alex/status").await?;
        assert!(r.status == 200 || r.status == 404, "{} {:?}", r.status, r.json);
        Ok(r.status == 200)
    }

    /// Alex names `user` with `categories`, they ask, Alex's feed carries the request, and it opens.
    async fn open_for(&mut self, user: Uuid, who: &mut Client, categories: Value) -> anyhow::Result<Uuid> {
        let r = self.name(user, json!({ "categories": categories })).await?;
        assert_eq!(r.status, 200, "{:?}", r.json);
        let id = self.ask(who).await?;
        self.fetch_feed().await?;
        let (_, opens, ..) = self.request(id).await?;
        self.settle_at(opens).await?;
        assert_eq!(self.request(id).await?.0, "active");
        Ok(id)
    }

    /// Sam's own grant on Alex's profile becomes `role` with `categories`.
    async fn grant_sam(&self, role: &str, categories: &[&str]) -> R {
        sqlx::query("update profile_grant set role = $3, categories = $4 where user_id = $1 and profile_id = $2")
            .bind(self.env.user("sam"))
            .bind(self.alex_id())
            .bind(role)
            .bind(categories)
            .execute(self.env.pool())
            .await?;
        Ok(())
    }

    /// The `break_glass.use` audit rows of one request.
    async fn uses(&self, id: Uuid) -> anyhow::Result<i64> {
        self.count(
            "select count(*) from audit_event where action = 'break_glass.use' and resource_ids = array[$1::text]",
            id,
        )
        .await
    }

    async fn text(&self, sql: &str, id: Uuid) -> anyhow::Result<String> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(id)
            .fetch_one(self.env.pool())
            .await?)
    }

    async fn count(&self, sql: &str, id: Uuid) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(id)
            .fetch_one(self.env.pool())
            .await?)
    }
}

/// `/api/me`'s entry for `alex`, or Null.
async fn me_alex(who: &mut Client) -> anyhow::Result<Value> {
    let me = who.get("/api/me").await?;
    assert_eq!(me.status, 200, "{:?}", me.json);
    Ok(me.json["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["slug"] == "alex")
        .cloned()
        .unwrap_or(Value::Null))
}

#[tokio::test]
async fn naming_a_contact_needs_an_owner_calendar_feed_and_step_up() -> R {
    let mut b = setup().await?;
    let carmen = b.carmen_id;
    // the feed is the owner's only channel: with it revoked, naming is refused
    let feeds = b.alex.get("/api/profiles/alex/calendar-feeds").await?;
    let feed_id = feeds.json["items"][0]["id"].as_str().unwrap_or_default().to_string();
    let gone = b
        .alex
        .delete(&format!("/api/profiles/alex/calendar-feeds/{feed_id}"))
        .await?;
    assert_eq!(gone.status, 200);
    let r = b.name(carmen, json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (409, "no_calendar_feed"), "{:?}", r.json);
    let made = b.alex.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(made.status, 201);
    // never sensitive, raw genome or a write; the delay is 12 to 168 hours
    let r = b
        .name(carmen, json!({"categories": ["read:summary", "read:sensitive"]}))
        .await?;
    assert_eq!(r.status, 422, "{:?}", r.json);
    let r = b.name(carmen, json!({"delay_hours": 6})).await?;
    assert_eq!(r.status, 422, "{:?}", r.json);
    // a stale session cannot widen access
    let mut stale = b.env.stale(b.env.user("alex")).await?;
    let r = stale
        .put(&format!("/api/profiles/alex/break-glass/contacts/{carmen}"), &json!({}))
        .await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "step_up_required"), "{:?}", r.json);
    let r = b.name(carmen, json!({})).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(
        r.json["categories"],
        json!(["read:labs", "read:records", "read:summary"])
    );
    assert_eq!(r.json["delay_hours"], 48);
    // only the owner names contacts
    let mut sam = b.sam().await?;
    let r = sam
        .put(&format!("/api/profiles/alex/break-glass/contacts/{carmen}"), &json!({}))
        .await?;
    assert_eq!(r.status, 403, "{:?}", r.json);
    Ok(())
}

/// The request opens at its delay (±1 s under an injected clock) once the owner feed has served it,
/// for 14 days; until then the contact reads nothing.
#[tokio::test]
async fn a_request_opens_at_its_delay_once_the_owner_feed_was_fetched() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    assert!(!b.reads(&mut carmen).await?);
    b.fetch_feed().await?;
    let (status, opens, ..) = b.request(id).await?;
    assert_eq!(status, "requested");
    let before = b.settle_at(opens - Duration::seconds(1)).await?;
    assert!(before.activated.is_empty());
    assert_eq!(b.request(id).await?.0, "requested");
    let after = b.settle_at(opens + Duration::seconds(1)).await?;
    assert_eq!(after.activated, vec![id]);
    let (status, _, activated, expires) = b.request(id).await?;
    assert_eq!(status, "active");
    assert_eq!(activated, Some(opens + Duration::seconds(1)));
    assert_eq!(expires, Some(opens + Duration::seconds(1) + Duration::days(14)));
    assert!(b.reads(&mut carmen).await?);
    // read-only: no import, review, write, grants, export or delete
    let me = me_alex(&mut carmen).await?;
    assert_eq!(me["role"], "viewer");
    assert_eq!(me["break_glass"], true);
    assert_eq!(me["scopes"], json!(["read:labs", "read:records", "read:summary"]));
    Ok(())
}

/// Past its delay with no feed fetch since the request it stays requested, and says why; a fetch
/// after the delay opens it at the contact's next request, or at the sweep.
#[tokio::test]
async fn without_a_feed_fetch_a_request_waits_and_a_later_fetch_opens_it() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({"delay_hours": 12})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    // the delay has passed (moved back here, as the clock would)
    sqlx::query(
        "update break_glass_request set requested_at = now() - interval '13 hours', \
         activates_at = now() - interval '1 hour' where id = $1",
    )
    .bind(id)
    .execute(b.env.pool())
    .await?;
    assert!(b.settle_at(Utc::now() + Duration::days(3)).await?.activated.is_empty());
    assert!(!b.reads(&mut carmen).await?);
    assert_eq!(b.request(id).await?.0, "requested");
    let view = b.alex.get("/api/profiles/alex/break-glass").await?;
    assert_eq!(
        view.json["open_requests"][0]["waiting_for_calendar"], true,
        "{:?}",
        view.json
    );
    let mine = carmen.get("/api/break-glass").await?;
    assert_eq!(
        mine.json["items"][0]["request"]["waiting_for_calendar"], true,
        "{:?}",
        mine.json
    );
    b.fetch_feed().await?;
    // the contact's next request opens it
    assert!(b.reads(&mut carmen).await?);
    assert_eq!(b.request(id).await?.0, "active");
    let view = b.alex.get("/api/profiles/alex/break-glass").await?;
    assert_eq!(view.json["open_requests"][0]["waiting_for_calendar"], false);

    // the sweep opens one too, with nobody coming back
    let mut sam = b.sam().await?;
    b.name(b.env.user("sam"), json!({"delay_hours": 12})).await?;
    let second = b.ask(&mut sam).await?;
    sqlx::query(
        "update break_glass_request set requested_at = now() - interval '13 hours', \
         activates_at = now() - interval '1 hour' where id = $1",
    )
    .bind(second)
    .execute(b.env.pool())
    .await?;
    b.fetch_feed().await?;
    let mut c = b.env.pool().acquire().await?;
    assert_eq!(settle(&mut c, None).await?.activated, vec![second]);
    Ok(())
}

#[tokio::test]
async fn a_cancelled_request_never_activates() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    // one open request at a time
    let again = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": b.alex_id(), "reason": "otra vez"}),
        )
        .await?;
    assert_eq!(again.status, 409, "{:?}", again.json);
    b.fetch_feed().await?;
    // the contact cannot cancel or revoke through the owner's routes
    let r = carmen
        .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/cancel"))
        .await?;
    assert_eq!(r.status, 404, "{:?}", r.json);
    let r = b
        .alex
        .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/cancel"))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["status"], "cancelled");
    let (_, opens, ..) = b.request(id).await?;
    assert!(b.settle_at(opens + Duration::days(1)).await?.activated.is_empty());
    assert_eq!(b.request(id).await?.0, "cancelled");
    assert!(!b.reads(&mut carmen).await?);
    // it cannot be revoked or cancelled twice, and the feed no longer shows it
    for (step, says) in [
        ("cancel", "only a request still waiting can be cancelled"),
        ("revoke", "only an active request can be revoked"),
    ] {
        let r = b
            .alex
            .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/{step}"))
            .await?;
        assert_eq!(r.status, 409, "{step} {:?}", r.json);
        assert!(r.json.to_string().contains(says), "{step} {:?}", r.json);
    }
    assert!(!b.fetch_feed().await?.contains(&format!("break-glass/{id}")));
    // a database row cannot be moved from cancelled to active either
    let forced = sqlx::query(
        "update break_glass_request set status = 'active', activated_at = now(), \
         expires_at = now() + interval '1 day' where id = $1",
    )
    .bind(id)
    .execute(b.env.pool())
    .await;
    assert!(forced.is_err(), "a cancelled request was moved to active");
    // a new request may follow
    b.ask(&mut carmen).await?;
    Ok(())
}

/// Sam's own viewer grant (read:summary) is the same after the request ends, by revoke and by expiry.
#[tokio::test]
async fn revoke_and_expiry_give_the_contact_their_own_grant_back_unchanged() -> R {
    let mut b = setup().await?;
    let sam_id = b.env.user("sam");
    let grant_sql = "select role, categories, break_glass, expires_at, granted_at, granted_by from profile_grant \
                     where user_id = $1 and profile_id = $2";
    type Grant = (
        String,
        Vec<String>,
        bool,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        Option<Uuid>,
    );
    let (pool, alex_profile) = (b.env.pool().clone(), b.env.profile("alex"));
    let grant = || {
        let pool = pool.clone();
        async move {
            let g: Grant = sqlx::query_as(grant_sql)
                .bind(sam_id)
                .bind(alex_profile)
                .fetch_one(&pool)
                .await?;
            anyhow::Ok(g)
        }
    };
    let original = grant().await?;
    let mut sam = b.sam().await?;
    let own = me_alex(&mut sam).await?;
    assert_eq!(
        (own["role"].clone(), own["scopes"].clone(), own["break_glass"].clone()),
        (json!("viewer"), json!(["read:summary"]), json!(false))
    );
    b.name(
        sam_id,
        json!({"categories": ["read:summary", "read:labs", "read:records"]}),
    )
    .await?;

    for ending in ["revoke", "expiry"] {
        let id = b.ask(&mut sam).await?;
        b.fetch_feed().await?;
        let (_, opens, ..) = b.request(id).await?;
        b.settle_at(opens).await?;
        let open = me_alex(&mut sam).await?;
        assert_eq!(
            open["scopes"],
            json!(["read:labs", "read:records", "read:summary"]),
            "{ending}"
        );
        assert_eq!(open["break_glass"], true);
        assert_eq!(
            grant().await?,
            original,
            "{ending}: the grant row moved while the request was open"
        );
        if ending == "revoke" {
            let r = b
                .alex
                .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/revoke"))
                .await?;
            assert_eq!(r.status, 200, "{:?}", r.json);
            assert_eq!(r.json["status"], "revoked");
        } else {
            let (.., expires) = b.request(id).await?;
            let expires = expires.unwrap_or_default();
            assert!(b.settle_at(expires - Duration::seconds(1)).await?.expired.is_empty());
            assert_eq!(b.settle_at(expires + Duration::seconds(1)).await?.expired, vec![id]);
            assert_eq!(b.request(id).await?.0, "expired");
        }
        let back = me_alex(&mut sam).await?;
        assert_eq!(back, own, "{ending}");
        assert_eq!(grant().await?, original, "{ending}");
    }
    Ok(())
}

/// What only break-glass reaches is never handed on: no token, consent, export, share link or calendar
/// feed; a token minted during the grant cannot read the profile, and a bearer token is refused on
/// REST. /api/me, the token list and export agree.
#[tokio::test]
async fn tokens_consents_export_links_and_feeds_refuse_what_only_break_glass_reaches() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(id).await?;
    b.settle_at(opens).await?;
    assert!(b.reads(&mut carmen).await?);
    let me = me_alex(&mut carmen).await?;
    assert_eq!(me["break_glass"], true, "{me}");

    let token = |profiles: Value| json!({"label": "Claude", "profiles": profiles, "scopes": ["read:summary"]});
    let r = carmen.post("/api/tokens", &token(json!(["alex"]))).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let r = carmen.post("/api/tokens", &token(json!(["carmen", "alex"]))).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let mut c = b.env.pool().acquire().await?;
    let consent = ownhealth_auth::oauth::ConsentIn {
        client_id: "https://app.example/oauth/client.json".into(),
        scopes: vec!["read:summary".into()],
        profile_ids: vec![b.alex_id()],
        default_profile: None,
        identity_mode: "full".into(),
        days: None,
    };
    let refused = ownhealth_auth::oauth::approve(&mut c, b.carmen_id, &consent).await;
    assert_eq!(
        refused
            .err()
            .and_then(|e| e.access_code().map(str::to_string))
            .as_deref(),
        Some("break_glass")
    );
    let r = carmen.post("/api/profiles/alex/export", &json!({"fmt": "zip"})).await?;
    assert_eq!(r.status, 403, "{:?}", r.json);
    // the IPS Bundle is an export too: a summary reader gets it on their own grant, never through
    // break-glass
    let r = carmen.post("/api/profiles/alex/export", &json!({"fmt": "ips"})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let r = carmen.post("/api/profiles/alex/shl", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "not_sharer"), "{:?}", r.json);
    let r = carmen.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let r = carmen.get("/api/profiles/alex/break-glass").await?;
    assert_eq!(r.status, 403, "{:?}", r.json);

    // a token minted during the grant, for Carmen's own profile: it lists only that one and cannot read
    // Alex's, over MCP or REST
    let made = carmen.post("/api/tokens", &token(json!(["carmen"]))).await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    assert_eq!(made.json["token"]["profiles"], json!(["carmen"]));
    let listed = carmen.get("/api/tokens").await?;
    assert_eq!(listed.status, 200, "{:?}", listed.json);
    let items = listed.json["items"].as_array().expect("token list items");
    let token_id = made.json["token"]["id"].as_str().expect("minted token id");
    assert!(
        items
            .iter()
            .any(|item| item["id"] == token_id && item["profiles"] == json!(["carmen"])),
        "{:?}",
        listed.json
    );
    for item in items {
        let profiles = item["profiles"].as_array().expect("token profiles");
        assert!(profiles.iter().all(|p| p.is_string() && p != "alex"), "{item}");
    }

    let plaintext = made.json["plaintext"].as_str().unwrap_or_default().to_string();
    for profile in ["carmen", "alex"] {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_health_status", "arguments": {"profile": profile},
                       "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                 "io.modelcontextprotocol/clientCapabilities": {}}}});
        let req = http::Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::ACCEPT, "application/json, text/event-stream")
            .header(http::header::AUTHORIZATION, format!("Bearer {plaintext}"))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "get_health_status")
            .body(axum::body::Body::from(call.to_string()))?;
        let res = tower::ServiceExt::oneshot(ownhealth_mcp::router(b.env.rt.clone()), req).await?;
        assert_eq!(res.status(), 200);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?;
        let answer: Value = serde_json::from_slice(&bytes)?;
        let result = &answer["result"];
        if profile == "carmen" {
            assert_eq!(result["isError"], false, "{answer}");
        } else {
            assert_eq!(result["isError"], true, "{answer}");
            assert_eq!(result["structuredContent"]["code"], "profile_not_granted", "{answer}");
        }
    }
    let mut bearer = b.env.anon();
    let r = bearer
        .send(
            http::Method::GET,
            "/api/profiles/alex/status",
            None,
            &[("authorization", &format!("Bearer {plaintext}"))],
        )
        .await?;
    assert_eq!(r.status, 403, "{:?}", r.json);

    // revoked: /api/me drops the profile, and nothing reads it
    let r = b
        .alex
        .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/revoke"))
        .await?;
    assert_eq!(r.status, 200);
    assert_eq!(me_alex(&mut carmen).await?, Value::Null);
    assert!(!b.reads(&mut carmen).await?);
    Ok(())
}

#[tokio::test]
async fn the_owner_feed_shows_the_request_at_once() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    // Sam reads Alex's records on his own grant and makes a feed of Alex's profile
    b.grant_sam("viewer", &["read:summary", "read:records"]).await?;
    let mut sam = b.sam().await?;
    let made = sam.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    let id = b.ask(&mut carmen).await?;
    let (requested, opens): (DateTime<Utc>, DateTime<Utc>) =
        sqlx::query_as("select requested_at, activates_at from break_glass_request where id = $1")
            .bind(id)
            .fetch_one(b.env.pool())
            .await?;
    let pool = b.env.pool().clone();
    let fed = || {
        let pool = pool.clone();
        async move {
            let at: Option<DateTime<Utc>> =
                sqlx::query_scalar("select owner_feed_at from break_glass_request where id = $1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await?;
            anyhow::Ok(at)
        }
    };
    // a feed of someone who does not own the profile, on the same profile, neither shows nor stamps
    // the request: the owner never heard of it
    let other = b.env.anon().get(made.json["path"].as_str().unwrap_or_default()).await?;
    assert_eq!(other.status, 200);
    let other = String::from_utf8(other.bytes)?;
    assert!(!other.contains("break-glass"), "{other}");
    assert_eq!(fed().await?, None);
    let text = b.fetch_feed().await?;
    let cal: Calendar = text.parse().map_err(anyhow::Error::msg)?;
    let events: Vec<_> = cal
        .components
        .iter()
        .filter_map(|c| match c {
            CalendarComponent::Event(e) => Some(e),
            _ => None,
        })
        .filter(|e| e.get_summary() == Some("OwnHealth: solicitud de acceso de emergencia"))
        .collect();
    assert_eq!(events.len(), 1, "{text}");
    let e = events[0];
    let secs = |t: DateTime<Utc>| t.timestamp();
    let start = match e.get_start() {
        Some(DatePerhapsTime::DateTime(CalendarDateTime::Utc(t))) => Some(secs(t)),
        _ => None,
    };
    let end = match e.get_end() {
        Some(DatePerhapsTime::DateTime(CalendarDateTime::Utc(t))) => Some(secs(t)),
        _ => None,
    };
    assert_eq!((start, end), (Some(secs(requested)), Some(secs(opens))));
    let description = e.get_description().unwrap_or_default();
    assert!(
        description.contains(&opens.format("%Y-%m-%d %H:%M UTC").to_string()),
        "{description}"
    );
    assert!(
        description.contains(&format!("https://testserver/family/break-glass/{id}")),
        "{description}"
    );
    // a generic feed names nobody
    assert!(!description.contains("Carmen"), "{description}");
    assert!(fed().await?.is_some());
    Ok(())
}

/// Request, cancel, activation, each use, expiry and revoke: each writes its audit row and an outbox
/// row for the owner, and the owner reads and clears the outbox.
#[tokio::test]
async fn every_step_writes_an_audit_row_and_an_outbox_row() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let alex = b.env.user("alex");
    let audit = "select count(*) from audit_event where action = $2 and resource_ids = array[$1::text]";
    let outbox = "select count(*) from notification_outbox where request_id = $1 and kind = $2 and user_id = $3";
    let rows = |id: Uuid, step: &'static str| {
        let pool = b.env.pool().clone();
        async move {
            let a: i64 = sqlx::query_scalar(audit)
                .bind(id.to_string())
                .bind(step)
                .fetch_one(&pool)
                .await?;
            let o: i64 = sqlx::query_scalar(outbox)
                .bind(id)
                .bind(step)
                .bind(alex)
                .fetch_one(&pool)
                .await?;
            anyhow::Ok((a, o))
        }
    };

    let first = b.ask(&mut carmen).await?;
    assert_eq!(rows(first, "break_glass.request").await?, (1, 1));
    b.alex
        .post0(&format!("/api/profiles/alex/break-glass/requests/{first}/cancel"))
        .await?;
    assert_eq!(rows(first, "break_glass.cancel").await?, (1, 1));

    let second = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(second).await?;
    b.settle_at(opens).await?;
    assert_eq!(rows(second, "break_glass.activate").await?, (1, 1));
    // one use per request the contact makes through it, however many checks the route runs
    assert_eq!(rows(second, "break_glass.use").await?, (0, 0));
    assert!(b.reads(&mut carmen).await?);
    assert_eq!(rows(second, "break_glass.use").await?, (1, 1));
    // listing the profile (with its open review count) is a use too
    assert_ne!(me_alex(&mut carmen).await?, Value::Null);
    assert_eq!(rows(second, "break_glass.use").await?, (2, 2));
    // a request of Carmen's that reads only her own profile, or her own requests, is not
    let own = carmen.get("/api/profiles/carmen/status").await?;
    assert_eq!(own.status, 200, "{:?}", own.json);
    let r = carmen.get("/api/break-glass").await?;
    assert_eq!(r.status, 200);
    assert_eq!(rows(second, "break_glass.use").await?, (2, 2));
    b.alex
        .post0(&format!("/api/profiles/alex/break-glass/requests/{second}/revoke"))
        .await?;
    assert_eq!(rows(second, "break_glass.revoke").await?, (1, 1));

    let third = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(third).await?;
    b.settle_at(opens).await?;
    let (.., expires) = b.request(third).await?;
    b.settle_at(expires.unwrap_or_default()).await?;
    assert_eq!(rows(third, "break_glass.expire").await?, (1, 1));
    // the audit rows name the request, never the reason
    let leaked = b
        .count(
            "select count(*) from audit_event where args_summary like '%hospital%' or tool like '%hospital%' or $1::uuid is null",
            third,
        )
        .await?;
    assert_eq!(leaked, 0);
    let mut c = b.env.pool().acquire().await?;
    assert!(ownhealth_core::audit::verify_chain(&mut c).await?.ok());

    // the owner reads the outbox and clears it; the contact has none
    let n = b.alex.get("/api/notifications").await?;
    assert_eq!(n.status, 200);
    let kinds: std::collections::BTreeSet<&str> = n.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ownhealth_core::break_glass::OUTBOX_KINDS.iter().copied().collect()
    );
    assert!(n.json["unread"].as_i64().unwrap_or_default() > 0);
    // every notice names who asked, the activation and the expiry too, which have no actor
    for i in n.json["items"].as_array().into_iter().flatten() {
        assert_eq!(
            i["contact"],
            json!({"user_id": b.carmen_id, "display_name": "Carmen Ortega"}),
            "{i}"
        );
    }
    // newest first, each with its instant
    let at: Vec<DateTime<Utc>> = n.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["created_at"].as_str().unwrap_or_default().parse())
        .collect::<Result<_, _>>()?;
    assert!(at.windows(2).all(|w| w[0] >= w[1]), "{at:?}");
    let read = b.alex.post("/api/notifications/read", &json!({})).await?;
    assert_eq!(read.status, 200, "{:?}", read.json);
    assert_eq!(b.alex.get("/api/notifications").await?.json["unread"], 0);
    assert_eq!(carmen.get("/api/notifications").await?.json["items"], json!([]));
    Ok(())
}

/// Removing a contact ends their open request, and only an owner of the profile hears of it.
#[tokio::test]
async fn removing_a_contact_ends_their_open_request() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(id).await?;
    b.settle_at(opens).await?;
    assert!(b.reads(&mut carmen).await?);
    let r = b
        .alex
        .delete(&format!("/api/profiles/alex/break-glass/contacts/{}", b.carmen_id))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(b.request(id).await?.0, "revoked");
    assert!(!b.reads(&mut carmen).await?);
    let again = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": b.alex_id(), "reason": "otra vez"}),
        )
        .await?;
    assert_eq!((again.status.as_u16(), again.code()), (404, "not_a_contact"));
    let sam_heard: i64 = b
        .count(
            "select count(*) from notification_outbox where user_id = $1",
            b.env.user("sam"),
        )
        .await?;
    assert_eq!(sam_heard, 0);
    Ok(())
}

/// Closing the login of the profile's last owner revokes an open request and removes the contacts:
/// after it nobody would hear of a use, and nobody could revoke the request.
#[tokio::test]
async fn closing_the_owners_login_revokes_an_open_request() -> R {
    let mut b = setup().await?;
    // Sam manages the profile, so the close is allowed
    b.grant_sam("guardian", &["read:summary"]).await?;
    let carmen_id = b.carmen_id;
    let mut carmen = b.carmen().await?;
    let id = b.open_for(carmen_id, &mut carmen, json!(["read:summary"])).await?;
    assert!(b.reads(&mut carmen).await?);
    let r = b.alex.delete("/api/account?confirm=Alex%20Rivera").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(b.request(id).await?.0, "revoked");
    assert!(!b.reads(&mut carmen).await?);
    let contacts = b
        .count(
            "select count(*) from break_glass_contact where profile_id = $1",
            b.alex_id(),
        )
        .await?;
    assert_eq!(contacts, 0);
    let again = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": b.alex_id(), "reason": "otra vez"}),
        )
        .await?;
    assert_eq!((again.status.as_u16(), again.code()), (404, "not_a_contact"));
    Ok(())
}

/// A request still waiting when the last owner's login closes is cancelled: its delay passing later
/// opens nothing.
#[tokio::test]
async fn closing_the_owners_login_cancels_a_waiting_request() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let fed = b
        .count(
            "select count(*) from break_glass_request where id = $1 and owner_feed_at is not null",
            id,
        )
        .await?;
    assert_eq!(fed, 1, "the owner feed served the request");
    let r = b.alex.delete("/api/account?confirm=Alex%20Rivera").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let (_, opens, ..) = b.request(id).await?;
    assert!(b.settle_at(opens + Duration::seconds(1)).await?.activated.is_empty());
    assert_eq!(b.request(id).await?.0, "cancelled");
    assert!(!b.reads(&mut carmen).await?);
    Ok(())
}

/// Close `user`'s login in a transaction of its own, as `DELETE /api/account` does.
fn close_login(pool: sqlx::PgPool, user: Uuid) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        ownhealth_auth::household::delete_account(&mut tx, user)
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        tx.commit().await?;
        Ok(())
    })
}

/// The backend of a transaction held at a pause point, found by the statement it ran last.
async fn paused_backend(pool: &sqlx::PgPool, last_statement: &str) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar(
        "select pid from pg_stat_activity where datname = current_database() \
         and state = 'idle in transaction' and query like $1",
    )
    .bind(last_statement)
    .fetch_one(pool)
    .await?)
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

/// A request that holds its contact while the last owner's login closes: both finish, and the closure,
/// which waited for the request, cancels it and removes the contact. Before, the closure changed the
/// profile key and then waited for the contact, while the request waited for the profile key (40P01).
#[tokio::test]
async fn a_request_holding_its_contact_and_the_owners_closure_both_finish() -> R {
    const POINT: &str = "break_glass.request.contact_locked";
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let r = b.name(b.carmen_id, json!({})).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let (pool, carmen, profile, alex) = (b.env.pool().clone(), b.carmen_id, b.alex_id(), b.env.user("alex"));
    let cp = ownhealth_core::testing::arm(POINT, carmen);
    let mut asking = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut c = pool.acquire().await?;
            Ok::<_, anyhow::Error>(
                ownhealth_core::break_glass::request(&mut c, carmen, profile, "En el hospital").await?,
            )
        })
    };
    ownhealth_core::testing::reached(POINT, carmen, &cp, &mut asking, std::time::Duration::from_secs(30)).await?;
    let asker = paused_backend(&pool, "select c.categories, c.delay_hours from break_glass_contact%").await?;
    let closing = close_login(pool.clone(), alex);
    wait_for_holder(&pool, asker, &closing).await?;
    cp.resume.notify_one();
    ownhealth_core::testing::disarm(POINT, carmen);
    let asked = asking.await?;
    let closed = closing.await?;
    assert!(
        asked.is_ok() && closed.is_ok(),
        "both finish, with no deadlock (40P01): request {asked:?}, closure {closed:?}"
    );
    let id = asked?.id;
    assert_eq!(b.request(id).await?.0, "cancelled");
    let contacts = b
        .count(
            "select count(*) from break_glass_contact where profile_id = $1",
            profile,
        )
        .await?;
    assert_eq!(contacts, 0);
    Ok(())
}

/// A settle that holds an expiring request while the last owner's login closes: both finish, and the
/// closure, which waited for the settle, finds the request expired. Before, the closure changed the
/// profile key and then waited for the request, while the settle's owner notice waited for the profile
/// key (40P01).
#[tokio::test]
async fn a_settle_holding_a_request_and_the_owners_closure_both_finish() -> R {
    const POINT: &str = "break_glass.settle.expired";
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let carmen_id = b.carmen_id;
    let mut carmen = b.carmen().await?;
    let id = b.open_for(carmen_id, &mut carmen, json!(["read:summary"])).await?;
    let at = b.request(id).await?.3.expect("an active request has an end");
    let (pool, profile, alex) = (b.env.pool().clone(), b.alex_id(), b.env.user("alex"));
    let cp = ownhealth_core::testing::arm(POINT, id);
    let mut settling = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut c = pool.acquire().await?;
            Ok::<_, anyhow::Error>(settle(&mut c, Some(at)).await?)
        })
    };
    ownhealth_core::testing::reached(POINT, id, &cp, &mut settling, std::time::Duration::from_secs(30)).await?;
    let settler = paused_backend(&pool, "update break_glass_request set status = 'expired'%").await?;
    let closing = close_login(pool.clone(), alex);
    wait_for_holder(&pool, settler, &closing).await?;
    cp.resume.notify_one();
    ownhealth_core::testing::disarm(POINT, id);
    let settled = settling.await?;
    let closed = closing.await?;
    assert!(
        settled.is_ok() && closed.is_ok(),
        "both finish, with no deadlock (40P01): settle {settled:?}, closure {closed:?}"
    );
    assert_eq!(settled?.expired, vec![id]);
    assert_eq!(b.request(id).await?.0, "expired");
    let contacts = b
        .count(
            "select count(*) from break_glass_contact where profile_id = $1",
            profile,
        )
        .await?;
    assert_eq!(contacts, 0);
    Ok(())
}

/// A contact named while the last owner's login closes never outlives the closure on the profile it
/// leaves with no owner: the naming waits for the closure and is refused. Before, it checked the
/// owner's grant and calendar feed before the closure committed, wrote after the closure's delete, and
/// the contact stayed.
#[tokio::test]
async fn a_contact_named_while_the_owners_login_closes_does_not_stay() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let (pool, carmen, profile, alex) = (b.env.pool().clone(), b.carmen_id, b.alex_id(), b.env.user("alex"));
    // the dev caller is Alex, the first owner; unlike a session cookie it does not wait for the
    // closure's session revoke, so the naming reaches its own checks
    b.env.settings.dev_auth = true;
    let mut dev = b.env.anon();
    {
        let mut c = pool.acquire().await?;
        let caller = ownhealth_auth::principal::dev_principal(&mut c).await?;
        assert_eq!(caller.and_then(|p| p.user_id), Some(alex));
    }
    let mut closing = pool.begin().await?;
    let closer: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *closing)
        .await?;
    ownhealth_auth::household::delete_account(&mut closing, alex)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let naming = tokio::spawn(async move {
        dev.put(&format!("/api/profiles/alex/break-glass/contacts/{carmen}"), &json!({}))
            .await
    });
    wait_for_holder(&pool, closer, &naming).await?;
    closing.commit().await?;
    let named = naming.await??;
    let owners = b
        .count(
            "select count(*) from profile_grant where profile_id = $1 and role = 'owner'",
            profile,
        )
        .await?;
    assert_eq!(owners, 0, "the closure left the profile with no owner");
    let contacts = b
        .count(
            "select count(*) from break_glass_contact where profile_id = $1",
            profile,
        )
        .await?;
    assert_eq!(
        contacts, 0,
        "no contact stays on a profile with no owner; the naming answered {} {:?}",
        named.status, named.json
    );
    assert_ne!(named.status, 200, "{:?}", named.json);
    Ok(())
}

/// Exports read with the caller's own grant: a summary reader keeps the IPS and the summary PDF while a
/// request is open, and neither carries what only the request opened.
#[tokio::test]
async fn exports_read_with_the_contacts_own_grant_only() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    // The Composition and Bundle IDs include the export date. Clinical entries and section
    // references identify exactly what the export contains.
    let content = |r: &Resp| {
        let entries = r.json["entry"].as_array().expect("IPS Bundle entries");
        let (first, clinical) = entries.split_first().expect("IPS Composition");
        assert_eq!(first["resource"]["resourceType"], "Composition");
        let sections = first["resource"]["section"].as_array().expect("IPS sections");
        assert!(!sections.is_empty());
        assert!(!clinical.is_empty());
        (sections.clone(), clinical.to_vec())
    };
    let note = json!({"kind": "visit_prep", "body": "Synthetic question?"});
    let note = b.alex.post("/api/profiles/alex/notes", &note).await?;
    assert_eq!(note.status, 201, "{:?}", note.json);
    let note = note.json["id"].as_str().unwrap_or_default().to_string();
    let own = sam.post("/api/profiles/alex/export", &json!({"fmt": "ips"})).await?;
    assert_eq!(own.status, 200, "{:?}", own.json);
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs", "read:records"]))
        .await?;
    assert_eq!(me_alex(&mut sam).await?["break_glass"], true);
    let ips = sam.post("/api/profiles/alex/export", &json!({"fmt": "ips"})).await?;
    assert_eq!(ips.status, 200, "{:?}", ips.json);
    // the same Bundle as on his own grant: nothing the request opened
    assert_eq!(content(&ips), content(&own));
    let pdf = sam.post("/api/profiles/alex/summary.pdf", &json!({})).await?;
    assert_eq!(pdf.status, 200, "{:?}", pdf.json);
    assert!(pdf.bytes.starts_with(b"%PDF"));
    let print = pdf.header("x-ownhealth-summary");
    let r = sam.get(&format!("/api/profiles/alex/summary/{print}/check")).await?;
    assert_eq!(
        (r.status.as_u16(), &r.json),
        (200, &json!({"may_be_outdated": false})),
        "his own grant is enough"
    );
    // the next-draw PDF and a gap letter print labs and records his own grant lacks; the plan on
    // screen still reads through the request
    let r = sam.get("/api/profiles/alex/next-draw.pdf").await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let r = sam.get("/api/profiles/alex/next-draw").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let r = sam.get("/api/profiles/alex/gaps/any/letter.pdf").await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    // the questions sheet has no reader through the request either, though the note itself opens
    let r = sam.get(&format!("/api/profiles/alex/notes/{note}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let r = sam.get("/api/profiles/alex/visit-questions").await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    for path in ["visit-questions/preview", "visit-questions.pdf"] {
        let body = json!({"ids": [format!("note:{note}:1")]});
        let r = sam.post(&format!("/api/profiles/alex/{path}"), &body).await?;
        assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    }

    // Carmen reaches the profile only through her request: no summary PDF either
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(id).await?;
    b.settle_at(opens).await?;
    assert!(b.reads(&mut carmen).await?);
    let r = carmen.post("/api/profiles/alex/summary.pdf", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let r = carmen.get("/api/profiles/alex/summary/0/check").await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    Ok(())
}

#[tokio::test]
async fn the_summary_pdf_uses_ordinary_grants_for_linked_relatives() -> R {
    use ownhealth_core::family::{self, FamilyCondition, MemberIn};
    use ownhealth_ingest_pdf::textcheck::assert_text_layer;

    let mut b = setup().await?;
    let mut carmen = b.carmen().await?;
    let profile = b.env.profile("carmen");
    {
        let mut tx = b.env.pool().begin().await?;
        let ordinary = b.env.profile("sam");
        set_grant(
            &mut tx,
            b.carmen_id,
            ordinary,
            "viewer",
            Some(&ownhealth_core::access::scope_set(["read:records"])),
            None,
            None,
        )
        .await?;
        for (relationship, linked) in [("MTH", ordinary), ("FTH", b.alex_id())] {
            let mut relative = MemberIn::new(profile, relationship);
            relative.conditions = vec![FamilyCondition {
                kind: "mi".into(),
                text: None,
                code_system: None,
                code: None,
                onset_age: Some(51),
                onset_approx: false,
                ..FamilyCondition::default()
            }];
            family::add(
                &mut tx,
                &relative,
                &SrcRef::New(SrcIn::manual(Some(b.carmen_id))),
                "person",
                None,
                Some(linked),
            )
            .await?;
        }
        tx.commit().await?;
    }

    let as_of = ownhealth_core::access::today_utc();
    let print = async |carmen: &mut Client| -> anyhow::Result<Vec<String>> {
        let r = carmen
            .post(
                "/api/profiles/carmen/summary.pdf",
                &json!({"lang": "en", "specialty": "cardiology", "as_of": as_of}),
            )
            .await?;
        assert_eq!(r.status, 200, "{:?}", r.json);
        Ok(assert_text_layer(&r.bytes, |_| Ok(())))
    };
    let before = print(&mut carmen).await?;
    assert!(
        before.iter().any(|line| line.contains(" mother fam.ascvd")),
        "{before:?}"
    );
    assert!(!before.iter().any(|line| line.contains("father")), "{before:?}");

    let id = b.open_for(b.carmen_id, &mut carmen, json!(["read:records"])).await?;
    let after = print(&mut carmen).await?;
    assert_eq!(after, before, "the emergency-only relative must not change the export");
    assert_eq!(b.uses(id).await?, 0, "the export must not record emergency access");

    let pedigree = carmen.get("/api/profiles/carmen/pedigree").await?;
    assert_eq!(pedigree.status, 200, "{:?}", pedigree.json);
    let patterns = pedigree.json["patterns"]["items"].as_array().expect("family patterns");
    assert!(
        patterns.iter().any(|item| {
            item["rule"] == "fam.ascvd" && item["rel"].as_array().is_some_and(|rel| rel.contains(&json!("FTH")))
        }),
        "{:?}",
        pedigree.json
    );
    assert_eq!(
        b.uses(id).await?,
        1,
        "the on-screen read still records emergency access"
    );
    Ok(())
}

/// A calendar feed reads as its creator with no browser session, so it never sees the request: a
/// contact with their own feed of the profile gets the same calendar, and no use is written.
#[tokio::test]
async fn a_contact_feed_never_carries_the_request() -> R {
    let mut b = setup().await?;
    b.grant_sam("viewer", &["read:summary", "read:records"]).await?;
    let mut sam = b.sam().await?;
    let made = sam.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    let path = made.json["path"].as_str().unwrap_or_default().to_string();
    let before = calendar_events(b.env.anon().get(&path).await?)?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let after = calendar_events(b.env.anon().get(&path).await?)?;
    assert_eq!(after, before);
    assert_eq!(b.uses(id).await?, 0);

    // Alex's unmeasured labs have due items. An ordinary grant that adds labs carries those events.
    let due = b.alex.get("/api/profiles/alex/due").await?;
    assert_eq!(due.status, 200, "{:?}", due.json);
    let lab_uids: Vec<String> = due.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| {
            i["labs"] == true && ["overdue", "due", "upcoming"].contains(&i["status"].as_str().unwrap_or_default())
        })
        .filter_map(|i| i["key"].as_str())
        .map(|key| ownhealth_api::routes::ics::uid(b.alex_id(), key))
        .collect();
    assert!(!lab_uids.is_empty(), "{:?}", due.json);
    let uids = |events: &[CalendarEvent]| events.iter().map(|e| e.0.clone()).collect::<Vec<_>>();
    assert!(lab_uids.iter().all(|u| !uids(&before).contains(u)), "{before:?}");
    b.grant_sam("viewer", &["read:summary", "read:records", "read:labs"])
        .await?;
    let with_labs = calendar_events(b.env.anon().get(&path).await?)?;
    assert!(lab_uids.iter().all(|u| uids(&with_labs).contains(u)), "{with_labs:?}");
    Ok(())
}

/// A feed made through break-glass would read without it and serve nothing: a contact whose own
/// grant lacks read:records cannot make one, even while the request adds it.
#[tokio::test]
async fn a_narrower_grant_makes_no_feed_through_break_glass() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    assert!(b.reads(&mut sam).await?);
    let r = sam.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    Ok(())
}

/// A guardian contact keeps its own role, but it never shares what break-glass opened.
#[tokio::test]
async fn a_guardian_contact_cannot_share_what_break_glass_opened() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let r = sam.post("/api/profiles/alex/shl", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "not_sharer"), "{:?}", r.json);
    let links: i64 = b
        .count("select count(*) from shl where profile_id = $1", b.alex_id())
        .await?;
    assert_eq!(links, 0);
    Ok(())
}

/// Break-glass reads only: a guardian contact cannot write through a category the request opened.
#[tokio::test]
async fn a_guardian_contact_cannot_write_through_what_break_glass_opened() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    assert!(b.reads(&mut sam).await?);
    let r = sam.put("/api/profiles/alex/prevention-answers", &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    // on his own grant the same write goes through
    b.grant_sam("guardian", &["read:summary", "read:records"]).await?;
    let r = sam.put("/api/profiles/alex/prevention-answers", &json!({})).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    Ok(())
}

/// An emergency grant row (profile_grant.break_glass, from before requests) is refused a token and an
/// OAuth consent like an open request.
#[tokio::test]
async fn an_emergency_grant_row_gets_no_token_or_consent() -> R {
    let b = setup().await?;
    sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(b.env.user("sam"))
    .bind(b.alex_id())
    .execute(b.env.pool())
    .await?;
    let mut sam = b.sam().await?;
    let r = sam
        .post(
            "/api/tokens",
            &json!({"label": "Claude", "profiles": ["alex"], "scopes": ["read:summary"]}),
        )
        .await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let mut c = b.env.pool().acquire().await?;
    let consent = ownhealth_auth::oauth::ConsentIn {
        client_id: "https://app.example/oauth/client.json".into(),
        scopes: vec!["read:summary".into()],
        profile_ids: vec![b.alex_id()],
        default_profile: None,
        identity_mode: "full".into(),
        days: None,
    };
    let refused = ownhealth_auth::oauth::approve(&mut c, b.env.user("sam"), &consent).await;
    assert_eq!(
        refused
            .err()
            .and_then(|e| e.access_code().map(str::to_string))
            .as_deref(),
        Some("break_glass")
    );
    Ok(())
}

/// A refused request read nothing: it writes no use. An answered one writes one.
#[tokio::test]
async fn a_refused_request_writes_no_use() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(id).await?;
    b.settle_at(opens).await?;
    let r = carmen.get("/api/profiles/alex/break-glass").await?;
    assert_eq!(r.status, 403, "{:?}", r.json);
    let r = carmen
        .post(
            "/api/tokens",
            &json!({"label": "Claude", "profiles": ["alex"], "scopes": ["read:summary"]}),
        )
        .await?;
    assert_eq!(r.status, 403, "{:?}", r.json);
    assert_eq!(b.uses(id).await?, 0);
    assert!(b.reads(&mut carmen).await?);
    assert_eq!(b.uses(id).await?, 1);
    Ok(())
}

/// A request whose time ran out but that no sweep has ended yet reads nothing and cannot be revoked.
#[tokio::test]
async fn an_unswept_expired_request_neither_reads_nor_revokes() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    b.fetch_feed().await?;
    let (_, opens, ..) = b.request(id).await?;
    b.settle_at(opens).await?;
    sqlx::query("update break_glass_request set expires_at = now() - interval '1 second' where id = $1")
        .bind(id)
        .execute(b.env.pool())
        .await?;
    // straight to the core, with no REST request (whose settle would expire it first)
    let mut c = b.env.pool().acquire().await?;
    let open = ownhealth_core::break_glass::active(&mut c, b.carmen_id, Some(b.alex_id())).await?;
    assert!(open.is_empty(), "{open:?}");
    let revoked = ownhealth_core::break_glass::end(
        &mut c,
        b.alex_id(),
        id,
        b.env.user("alex"),
        ownhealth_core::break_glass::End::Revoke,
    )
    .await;
    assert!(matches!(revoked, Err(ownhealth_core::Error::Review(_))), "{revoked:?}");
    assert_eq!(b.request(id).await?.0, "active");
    Ok(())
}

/// A failing settle is logged, and every request goes on: an unopened request stays closed.
#[tokio::test]
async fn a_settle_that_fails_stops_no_request() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({"delay_hours": 12})).await?;
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    sqlx::query(
        "update break_glass_request set requested_at = now() - interval '13 hours', \
         activates_at = now() - interval '1 hour' where id = $1",
    )
    .bind(id)
    .execute(b.env.pool())
    .await?;
    b.fetch_feed().await?;
    // from here on every settle fails: the due request cannot be moved
    sqlx::query(
        "create function bg_test_fail() returns trigger language plpgsql as \
         $$ begin raise exception 'settle fails here'; end $$",
    )
    .execute(b.env.pool())
    .await?;
    sqlx::query(
        "create trigger bg_test_fail before update on break_glass_request \
         for each row execute function bg_test_fail()",
    )
    .execute(b.env.pool())
    .await?;
    let me = b.alex.get("/api/me").await?;
    assert_eq!(me.status, 200, "{:?}", me.json);
    assert!(!b.reads(&mut carmen).await?);
    assert_eq!(b.request(id).await?.0, "requested");
    Ok(())
}

/// The reason is free text: a NUL byte is refused with a 422, not a 500; and the profile may be named by
/// its slug as well as its id.
#[tokio::test]
async fn a_request_takes_a_slug_and_refuses_a_nul_in_the_reason() -> R {
    let mut b = setup().await?;
    b.name(b.carmen_id, json!({})).await?;
    let mut carmen = b.carmen().await?;
    let r = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": "alex", "reason": "a\u{0}b"}),
        )
        .await?;
    assert_eq!(r.status, 422, "{:?}", r.json);
    assert_eq!(r.json["detail"][0]["loc"], json!(["body", "reason"]), "{:?}", r.json);
    let r = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": "alex", "reason": "En el hospital"}),
        )
        .await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    assert_eq!(r.json["profile_id"], json!(b.alex_id()));
    // a profile that did not name her answers the same whether it exists or not
    for other in ["lucia", "nobody"] {
        let r = carmen
            .post(
                "/api/break-glass/requests",
                &json!({"profile": other, "reason": "En el hospital"}),
            )
            .await?;
        assert_eq!(
            (r.status.as_u16(), r.code()),
            (404, "not_a_contact"),
            "{other} {:?}",
            r.json
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_request_accepts_an_unhyphenated_profile_uuid() -> R {
    let mut b = setup().await?;
    let named = b.name(b.carmen_id, json!({})).await?;
    assert_eq!(named.status, 200, "{:?}", named.json);
    let mut carmen = b.carmen().await?;
    let r = carmen
        .post(
            "/api/break-glass/requests",
            &json!({"profile": b.alex_id().simple().to_string(), "reason": "En el hospital"}),
        )
        .await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    assert_eq!(r.json["profile_id"], json!(b.alex_id()));
    Ok(())
}

#[tokio::test]
async fn a_request_prefers_a_profile_uuid_over_a_matching_slug() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let feed = sam.post("/api/profiles/sam/calendar-feeds", &json!({})).await?;
    assert_eq!(feed.status, 201, "{:?}", feed.json);
    let named = sam
        .put(
            &format!("/api/profiles/sam/break-glass/contacts/{}", b.carmen_id),
            &json!({}),
        )
        .await?;
    assert_eq!(named.status, 200, "{:?}", named.json);
    let alex_id = b.alex_id();
    sqlx::query("update profile set slug = $1 where id = $2")
        .bind(alex_id.to_string())
        .bind(b.env.profile("sam"))
        .execute(b.env.pool())
        .await?;

    let mut carmen = b.carmen().await?;
    let body = json!({"profile": alex_id, "reason": "En el hospital"});
    // A designation on the slug match does not grant emergency access to the UUID match.
    let r = carmen.post("/api/break-glass/requests", &body).await?;
    assert_eq!((r.status.as_u16(), r.code()), (404, "not_a_contact"), "{:?}", r.json);

    let named = b.name(b.carmen_id, json!({})).await?;
    assert_eq!(named.status, 200, "{:?}", named.json);
    let r = carmen.post("/api/break-glass/requests", &body).await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    assert_eq!(r.json["profile_id"], json!(alex_id));
    Ok(())
}

#[tokio::test]
async fn a_guardian_contact_cannot_retract_a_document_break_glass_opened() -> R {
    check_document_change_needs_own_scope("retract", json!({"reason": "x"})).await
}

#[tokio::test]
async fn a_guardian_contact_cannot_move_a_document_break_glass_opened() -> R {
    check_document_change_needs_own_scope("assign", json!({"profile": "sam"})).await
}

/// Check each change in its own test so a failure on one route cannot hide a failure on the other.
async fn check_document_change_needs_own_scope(action: &str, body: Value) -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, $3, 'nota.pdf', 'application/pdf', 10, 'other') returning id",
    )
    .bind(b.env.fam().household_id)
    .bind(b.alex_id())
    .bind(vec![1u8; 32])
    .fetch_one(b.env.pool())
    .await?;
    let state = "select profile_id, status::text from document where id = $1";
    let before: (Option<Uuid>, String) = sqlx::query_as(state).bind(doc).fetch_one(b.env.pool()).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let r = sam.get(&format!("/api/documents/{doc}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);

    let endpoint = format!("/api/documents/{doc}/{action}");
    let r = sam.post(&endpoint, &body).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let after: (Option<Uuid>, String) = sqlx::query_as(state).bind(doc).fetch_one(b.env.pool()).await?;
    assert_eq!(after, before);

    b.grant_sam("guardian", &["read:summary", "read:records"]).await?;
    let r = sam.post(&endpoint, &body).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    Ok(())
}

/// Break-glass reads only: a guardian contact sees a review item the request opened, and cannot
/// accept, reject, dismiss or reopen it.
#[tokio::test]
async fn a_guardian_contact_cannot_decide_a_review_item_break_glass_opened() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let item = candidate(&b, None).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let r = sam.get(&format!("/api/review/{item}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    for action in ["accept", "reject", "dismiss"] {
        let r = sam
            .post(&format!("/api/review/{item}/{action}"), &json!({"reason": "x"}))
            .await?;
        assert_eq!(
            (r.status.as_u16(), r.code()),
            (403, "break_glass"),
            "{action}: {:?}",
            r.json
        );
    }
    let status = "select status from review_item where id = $1";
    assert_eq!(b.text(status, item).await?, "open");
    // Reject with his own grant so the item is eligible to reopen.
    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let r = sam
        .post(&format!("/api/review/{item}/reject"), &json!({"reason": "x"}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    b.grant_sam("guardian", &["read:summary"]).await?;
    let r = sam.post(&format!("/api/review/{item}/reopen"), &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    assert_eq!(b.text(status, item).await?, "rejected");
    Ok(())
}

/// A held imaging study (slice 41) shows only with `read:records`. An open request may give that
/// read, and the list, its count and `/api/me` then show the study; deciding it still needs
/// `read:records` on the contact's own grant.
#[tokio::test]
async fn a_held_study_shows_through_break_glass_but_only_the_own_grant_decides_it() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let item = held_study(&b).await?;
    let mut sam = b.sam().await?;
    let shown = |r: &Resp| (r.json["open"].clone(), r.json["items"].as_array().map_or(0, Vec::len));
    let r = sam.get(&format!("/api/review/{item}")).await?;
    assert_eq!(r.status, 404, "{:?}", r.json);
    let list = sam.get("/api/review").await?;
    assert_eq!(list.status, 200, "{:?}", list.json);
    assert_eq!(shown(&list), (json!(0), 0), "{:?}", list.json);
    assert_eq!(sam.get("/api/me").await?.json["review_open"], 0);

    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let r = sam.get(&format!("/api/review/{item}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let list = sam.get("/api/review").await?;
    assert_eq!(shown(&list), (json!(1), 1), "{:?}", list.json);
    assert_eq!(list.json["items"][0]["id"], json!(item.to_string()));
    assert_eq!(sam.get("/api/me").await?.json["review_open"], 1);
    for action in ["accept", "reject", "dismiss"] {
        let r = sam
            .post(&format!("/api/review/{item}/{action}"), &json!({"reason": "x"}))
            .await?;
        assert_eq!(
            (r.status.as_u16(), r.code()),
            (403, "break_glass"),
            "{action}: {:?}",
            r.json
        );
    }
    assert_eq!(
        b.text("select status from review_item where id = $1", item).await?,
        "open"
    );
    Ok(())
}

type CalendarEvent = (String, String);

fn calendar_events(resp: Resp) -> anyhow::Result<Vec<CalendarEvent>> {
    assert_eq!(resp.status, 200, "{:?}", resp.json);
    let text = String::from_utf8(resp.bytes)?;
    let cal: Calendar = text.parse().map_err(anyhow::Error::msg)?;
    let mut events: Vec<_> = cal
        .components
        .iter()
        .filter_map(|component| {
            let CalendarComponent::Event(event) = component else {
                return None;
            };
            Some((
                event.get_uid().unwrap_or_default().to_string(),
                event.get_summary().unwrap_or_default().to_string(),
            ))
        })
        .collect();
    events.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(events)
}

#[test]
fn calendar_event_comparison_ignores_rescheduling_at_utc_midnight() -> R {
    let feed = |date| Resp {
        status: http::StatusCode::OK,
        headers: http::HeaderMap::new(),
        bytes: format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:lab-check@example.test\r\nDTSTART;VALUE=DATE:{date}\r\n\
             SUMMARY:Lab check\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
        .into_bytes(),
        json: Value::Null,
    };
    let before = calendar_events(feed("20261123"))?;
    let after = calendar_events(feed("20261124"))?;
    assert_eq!(before.len(), 1);
    assert_eq!(after, before);
    Ok(())
}

fn lab(profile: Uuid, value: &str, sensitive: bool) -> anyhow::Result<ObservationIn> {
    Ok(ObservationIn::from_json(json!({
        "profile_id": profile,
        "category": "laboratory",
        "printed_name": "Colesterol LDL",
        "printed_value": value,
        "printed_unit": "mg/dL",
        "value_num": value,
        "loinc": "13457-7",
        "alias_group": "ldl_c",
        "unit_ucum": "mg/dL",
        "value_canonical": value,
        "unit_canonical": "mg/dL",
        "derivation_version": "test",
        "effective_at": "2025-09-14T08:00:00+00:00",
        "sensitivity": if sensitive { json!(["sexual_health"]) } else { json!([]) },
    }))?)
}

async fn candidate(b: &Bg, document_id: Option<Uuid>) -> anyhow::Result<Uuid> {
    let profile = b.alex_id();
    let mut conn = b.env.pool().acquire().await?;
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(b.env.fam().household_id),
            profile_id: Some(profile),
            document_id,
            kind: "candidate_row".into(),
            payload: json!({
                "observation": lab(profile, "97", false)?,
                "src": {"kind": "manual", "profile_id": profile},
            }),
            ..Default::default()
        },
    )
    .await?)
}

/// An `imaging_study` review item on Alex's profile, as the DICOM import holds one.
async fn held_study(b: &Bg) -> anyhow::Result<Uuid> {
    let profile = b.alex_id();
    let mut conn = b.env.pool().acquire().await?;
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(b.env.fam().household_id),
            profile_id: Some(profile),
            kind: "imaging_study".into(),
            payload: json!({
                "reason": "identity_mismatch",
                "study_uid": "1.2.826.0.1.3680043.10.41.1",
                "patient": {"name": "RIVERA^ALEX", "id": "MRN-41"},
            }),
            ..Default::default()
        },
    )
    .await?)
}

async fn lab_document(b: &Bg) -> anyhow::Result<Uuid> {
    document(b, "lab_report").await
}

/// A one-page PDF of this type on Alex's profile.
async fn document(b: &Bg, doc_type: &'static str) -> anyhow::Result<Uuid> {
    let bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf");
    let profile = b.alex_id();
    let sha = b.env.rt.blobs.put_bytes(BlobOwner::Profile(profile), bytes)?;
    let mut conn = b.env.pool().acquire().await?;
    let doc = create_document(
        &mut conn,
        &NewDocument {
            doc_type: Some(doc_type),
            pages: Some(1),
            ..NewDocument::upload(
                b.env.fam().household_id,
                Some(profile),
                &sha,
                "application/pdf",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    Ok(doc.id)
}

async fn identity_review_checks_source_scope(emergency: bool) -> R {
    ownhealth_ingest_pdf::register();
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let doc = lab_document(&b).await?;
    let target = b.env.profile("sam");
    let item = {
        let mut conn = b.env.pool().acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(b.env.fam().household_id),
                profile_id: Some(b.alex_id()),
                document_id: Some(doc),
                kind: "document_identity".into(),
                payload: json!({"suggested_profile_id": target}),
                ..Default::default()
            },
        )
        .await?
    };
    let mut sam = b.sam().await?;
    if emergency {
        b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    }
    let endpoint = format!("/api/review/{item}/accept");
    let r = sam.post(&endpoint, &json!({})).await?;
    assert_eq!(
        (r.status.as_u16(), r.code()),
        (403, if emergency { "break_glass" } else { "insufficient_scope" }),
        "{:?}",
        r.json
    );
    assert_eq!(
        b.text("select status from review_item where id = $1", item).await?,
        "open"
    );
    assert_eq!(
        b.text("select profile_id::text from document where id = $1", doc)
            .await?,
        b.alex_id().to_string()
    );

    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let r = sam.post(&endpoint, &json!({})).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(
        b.text("select profile_id::text from document where id = $1", doc)
            .await?,
        target.to_string()
    );
    Ok(())
}

#[tokio::test]
async fn identity_review_denies_a_move_with_only_emergency_document_scope() -> R {
    identity_review_checks_source_scope(true).await
}

#[tokio::test]
async fn identity_review_denies_a_move_without_document_scope_on_an_ordinary_grant() -> R {
    identity_review_checks_source_scope(false).await
}

#[tokio::test]
async fn bulk_review_needs_the_ordinary_document_scope() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let doc = lab_document(&b).await?;
    let item = candidate(&b, Some(doc)).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let body = json!({"document_id": doc});
    let r = sam.post("/api/review/bulk-accept", &body).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    assert_eq!(
        b.text("select status from review_item where id = $1", item).await?,
        "open"
    );

    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let r = sam.post("/api/review/bulk-accept", &body).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["accepted"], json!([item]));
    Ok(())
}

#[tokio::test]
async fn sensitive_labs_need_both_scopes_on_the_same_grant() -> R {
    let mut b = setup().await?;
    let profile = b.alex_id();
    let (plain, sensitive) = {
        let mut tx = b.env.pool().begin().await?;
        let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
        let plain = commit_observation(&mut tx, &lab(profile, "97", false)?, &src, CommitOptions::new("person"))
            .await?
            .id;
        let sensitive = commit_observation(&mut tx, &lab(profile, "111", true)?, &src, CommitOptions::new("person"))
            .await?
            .id;
        tx.commit().await?;
        (plain, sensitive)
    };
    b.grant_sam("viewer", &["read:sensitive"]).await?;
    let mut sam = b.sam().await?;
    let endpoint = "/api/profiles/alex/observations?category=laboratory";
    assert_eq!(sam.get(endpoint).await?.status, 403);
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let r = sam.get(endpoint).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let ids = |value: &Value| {
        value["items"]
            .as_array()
            .expect("observations contains an items array")
            .iter()
            .map(|item| item["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&r.json), vec![json!(plain)]);
    b.grant_sam("viewer", &["read:labs", "read:sensitive"]).await?;
    let r = sam.get(endpoint).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(ids(&r.json).len(), 2);
    assert!(ids(&r.json).contains(&json!(sensitive)));
    Ok(())
}

#[tokio::test]
async fn emergency_lab_access_cannot_quote_the_text_of_a_sensitive_report() -> R {
    let mut b = setup().await?;
    let profile = b.alex_id();
    let doc = lab_document(&b).await?;
    let text = "Colesterol LDL 97 mg/dL";
    let mut tx = b.env.pool().begin().await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content)
         values ($1, 1, 595, 842, true, $2)",
    )
    .bind(doc)
    .bind(text)
    .execute(&mut *tx)
    .await?;
    let mut citation = SrcIn::new("document_region");
    citation.profile_id = Some(profile);
    citation.document_id = Some(doc);
    citation.page_no = Some(1);
    citation.bbox = Some([10.0, 20.0, 30.0, 40.0]);
    citation.actor_kind = "system".into();
    let plain = commit_observation(
        &mut tx,
        &lab(profile, "97", false)?,
        &SrcRef::New(citation.clone()),
        CommitOptions::new("person"),
    )
    .await?;
    citation.bbox = Some([10.0, 60.0, 30.0, 80.0]);
    commit_observation(
        &mut tx,
        &lab(profile, "111", true)?,
        &SrcRef::New(citation),
        CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;

    b.grant_sam("viewer", &["read:sensitive", "read:documents_text"])
        .await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let endpoint = format!("/api/sources/{}?include_text=true", plain.src_id);
    let r = sam.get(&endpoint).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["text"], Value::Null);

    b.grant_sam("viewer", &["read:labs", "read:sensitive", "read:documents_text"])
        .await?;
    let r = sam.get(&endpoint).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["text"]["text"], text);
    Ok(())
}

#[tokio::test]
async fn only_an_emergency_read_fails_if_recording_a_use_fails() -> R {
    let mut b = setup().await?;
    b.grant_sam("viewer", &["read:records"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:summary"])).await?;
    sqlx::raw_sql(
        "create function reject_use() returns trigger language plpgsql as
         $$ begin raise exception 'cannot audit this use'; end $$;
         create trigger reject_use before insert on audit_event
         for each row when (new.action = 'break_glass.use') execute function reject_use();",
    )
    .execute(b.env.pool())
    .await?;
    let r = sam.get("/api/profiles/alex/status").await?;
    assert_eq!(r.status, 500, "{:?}", r.json);
    let r = sam.post("/api/profiles/alex/calendar-feeds", &json!({})).await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    assert!(r.json["path"].as_str().is_some());
    let r = sam.get("/api/profiles/alex/calendar-feeds").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(
        b.count(
            "select count(*) from calendar_feed where created_by = $1",
            b.env.user("sam")
        )
        .await?,
        1
    );
    assert_eq!(b.uses(id).await?, 0);
    Ok(())
}

#[tokio::test]
async fn the_owner_can_see_open_requests_older_than_the_history_window() -> R {
    let mut b = setup().await?;
    let mut sam = b.sam().await?;
    let active = b.open_for(b.env.user("sam"), &mut sam, json!(["read:summary"])).await?;
    let mut carmen = b.carmen().await?;
    assert_eq!(b.name(b.carmen_id, json!({})).await?.status, 200);
    let pending = b.ask(&mut carmen).await?;
    sqlx::query(
        "insert into break_glass_request
         (profile_id, contact_user_id, categories, reason, requested_at, activates_at, status, ended_at)
         select $1, $2, array['read:summary'], 'Request history',
                now() + i * interval '1 second', now() + interval '1 day', 'cancelled', now()
         from generate_series(1, 101) as i",
    )
    .bind(b.alex_id())
    .bind(b.carmen_id)
    .execute(b.env.pool())
    .await?;
    let r = b.alex.get("/api/profiles/alex/break-glass").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let open = r.json["open_requests"]
        .as_array()
        .expect("open requests are separate from history");
    assert_eq!(open.len(), 2);
    assert!(open.iter().any(|r| r["id"] == json!(active) && r["status"] == "active"));
    assert!(
        open.iter()
            .any(|r| r["id"] == json!(pending) && r["status"] == "requested")
    );
    let history = r.json["requests"].as_array().expect("closed requests array");
    assert_eq!(history.len(), 100);
    assert!(history.iter().all(|r| r["status"] == "cancelled"));
    Ok(())
}

#[tokio::test]
async fn management_and_notice_reads_write_one_audit_each() -> R {
    let mut b = setup().await?;
    let mut carmen = b.carmen().await?;
    let owner = b.env.user("alex");
    for (client, endpoint, actor, tool, profile) in [
        (
            &mut b.alex,
            "/api/profiles/alex/break-glass",
            owner,
            "break_glass.owner_view",
            Some(b.env.profile("alex")),
        ),
        (&mut carmen, "/api/break-glass", b.carmen_id, "break_glass.mine", None),
    ] {
        assert_eq!(client.get(endpoint).await?.status, 200);
        assert_eq!(read_audits(&b.env, actor, tool, profile).await?, 1, "{endpoint}");
    }
    assert_eq!(b.alex.get("/api/notifications").await?.status, 200);
    assert_eq!(read_audits(&b.env, owner, "break_glass.notices", None).await?, 1);
    Ok(())
}

async fn read_audits(env: &Env, actor: Uuid, tool: &str, profile: Option<Uuid>) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from audit_event where action = 'read' and actor_id = $1 and tool = $2
         and profile_id is not distinct from $3",
    )
    .bind(actor)
    .bind(tool)
    .bind(profile)
    .fetch_one(env.pool())
    .await?)
}

#[tokio::test]
async fn me_counts_only_profiles_the_caller_can_review() -> R {
    let mut b = setup().await?;
    candidate(&b, None).await?;
    let mut carmen = b.carmen().await?;
    b.open_for(b.carmen_id, &mut carmen, json!(["read:summary"])).await?;
    let mut sam = b.sam().await?;
    for who in [&mut carmen, &mut sam] {
        let me = who.get("/api/me").await?;
        let review = who.get("/api/review").await?;
        assert_eq!(me.status, 200, "{:?}", me.json);
        assert_eq!(review.status, 200, "{:?}", review.json);
        assert_eq!(review.json["open"], 0);
        assert_eq!(me.json["review_open"], 0);
    }
    b.grant_sam("guardian", &["read:labs"]).await?;
    assert_eq!(sam.get("/api/me").await?.json["review_open"], 1);
    Ok(())
}

#[tokio::test]
async fn denial_suggests_ordinary_profiles_and_a_valid_emergency_slug_still_reads() -> R {
    let mut b = setup().await?;
    let mut carmen = b.carmen().await?;
    let id = b.open_for(b.carmen_id, &mut carmen, json!(["read:summary"])).await?;
    let unknown = carmen.get("/api/profiles/unknown/status").await?;
    assert_eq!((unknown.status.as_u16(), unknown.code()), (404, "profile_not_granted"));
    assert_eq!(unknown.json["detail"]["allowed"], json!(["carmen"]));
    assert_eq!(b.uses(id).await?, 0);
    assert!(b.reads(&mut carmen).await?);
    assert_eq!(b.uses(id).await?, 1);
    Ok(())
}

#[tokio::test]
async fn unread_request_and_activation_notices_outlast_the_recent_use_window() -> R {
    let mut b = setup().await?;
    let mut carmen = b.carmen().await?;
    let request = b.open_for(b.carmen_id, &mut carmen, json!(["read:summary"])).await?;
    sqlx::query(
        "insert into notification_outbox (user_id, profile_id, kind, request_id, created_at)
         select $1, $2, 'break_glass.use', $3, now() + i * interval '1 second'
         from generate_series(1, 201) as i",
    )
    .bind(b.env.user("alex"))
    .bind(b.alex_id())
    .bind(request)
    .execute(b.env.pool())
    .await?;
    let r = b.alex.get("/api/notifications").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["unread"], 203);
    let notices = r.json["items"].as_array().expect("notification items array");
    let priority_ids: Vec<_> = notices
        .iter()
        .filter(|n| n["kind"] != "break_glass.use")
        .map(|n| n["id"].clone())
        .collect();
    assert_eq!(priority_ids.len(), 2);
    assert_eq!(notices.iter().filter(|n| n["kind"] == "break_glass.use").count(), 200);
    let r = b
        .alex
        .post("/api/notifications/read", &json!({"ids": priority_ids}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["read"], 2);
    let r = b.alex.get("/api/notifications").await?;
    assert_eq!(r.json["items"].as_array().expect("notification items array").len(), 200);
    Ok(())
}
async fn record(b: &Bg, kind: &str, payload: Value) -> R {
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    let mut conn = b.env.pool().acquire().await?;
    let row = RecordIn::from_json(kind, payload)?;
    let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
    add_record(&mut conn, &row, &src, RecordOptions::new("person")).await?;
    Ok(())
}

async fn seed_medications(b: &Bg) -> R {
    record(
        b,
        "medication",
        json!({
            "profile_id": b.alex_id(), "name": "Atorvastatina", "strength": "20 mg", "started": "2025-01-01",
        }),
    )
    .await?;
    record(
        b,
        "medication",
        json!({
            "profile_id": b.alex_id(), "name": "Truvada", "started": "2025-02-01", "sensitivity": ["sexual_health"],
        }),
    )
    .await
}

async fn seed_genome(b: &Bg) -> R {
    use ownhealth_genome::synthetic;
    let mut conn = b.env.pool().acquire().await?;
    synthetic::seed_genome(
        &mut conn,
        &b.env.rt.blobs,
        b.env.fam().household_id,
        b.alex_id(),
        &synthetic::alex_facts(),
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    Ok(())
}

async fn seed_conditions(b: &Bg) -> R {
    record(
        b,
        "condition",
        json!({
            "profile_id": b.alex_id(), "text": "Plain condition", "onset": "2021-11-09",
        }),
    )
    .await?;
    record(
        b,
        "condition",
        json!({
            "profile_id": b.alex_id(), "text": "Sensitive condition", "onset": "2023-01-01",
            "sensitivity": ["mental_health"],
        }),
    )
    .await
}

fn assert_visible(body: &Value, collection: &str, field: &str, plain: &str, sensitive: &str, show_sensitive: bool) {
    let rows = body[collection]
        .as_array()
        .expect("response has the requested collection");
    assert!(rows.iter().any(|r| r[field] == plain), "{body}");
    assert_eq!(rows.iter().any(|r| r[field] == sensitive), show_sensitive, "{body}");
}

async fn assert_scope_sources(
    b: &mut Bg,
    emergency: &str,
    ordinary: &[&str],
    paths: &[(&str, &str, &str, &str, &str)],
) -> R {
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", ordinary).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!([emergency])).await?;
    for &(path, collection, field, plain, sensitive) in paths {
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        assert_visible(&r.json, collection, field, plain, sensitive, false);
    }

    let mut full = ordinary.to_vec();
    full.push(emergency);
    b.grant_sam("viewer", &full).await?;
    for &(path, collection, field, plain, sensitive) in paths {
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        assert_visible(&r.json, collection, field, plain, sensitive, true);
    }
    Ok(())
}

#[tokio::test]
async fn records_list_keeps_sensitive_rows_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_conditions(&b).await?;
    assert_scope_sources(
        &mut b,
        "read:records",
        &["read:summary", "read:sensitive"],
        &[(
            "/api/profiles/alex/records/condition",
            "items",
            "title",
            "Plain condition",
            "Sensitive condition",
        )],
    )
    .await
}

#[tokio::test]
async fn timeline_keeps_sensitive_records_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_conditions(&b).await?;
    assert_scope_sources(
        &mut b,
        "read:records",
        &["read:summary", "read:sensitive"],
        &[
            (
                "/api/profiles/alex/timeline",
                "events",
                "title",
                "Plain condition",
                "Sensitive condition",
            ),
            (
                "/api/profiles/alex/timeline",
                "spans",
                "label",
                "Plain condition",
                "Sensitive condition",
            ),
        ],
    )
    .await
}

#[tokio::test]
async fn trend_keeps_sensitive_medicine_annotations_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_medications(&b).await?;
    assert_scope_sources(
        &mut b,
        "read:records",
        &["read:labs", "read:sensitive"],
        &[(
            "/api/profiles/alex/trend?code=ldl_c",
            "annotations",
            "label",
            "Atorvastatina 20 mg",
            "Truvada",
        )],
    )
    .await
}

#[tokio::test]
async fn family_history_keeps_sensitive_relatives_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    for (name, sensitivity) in [
        ("Plain relative", json!([])),
        ("Sensitive relative", json!(["mental_health"])),
    ] {
        let r = b
            .alex
            .post(
                "/api/profiles/alex/family",
                &json!({
                    "relationship": "FTH", "display_name": name, "sensitivity": sensitivity,
                }),
            )
            .await?;
        assert_eq!(r.status, 201, "{:?}", r.json);
    }
    assert_scope_sources(
        &mut b,
        "read:records",
        &["read:summary", "read:sensitive"],
        &[(
            "/api/profiles/alex/family",
            "items",
            "display_name",
            "Plain relative",
            "Sensitive relative",
        )],
    )
    .await
}

#[tokio::test]
async fn genome_keeps_sensitive_findings_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_genome(&b).await?;
    let r = b
        .alex
        .post("/api/profiles/alex/genome/consent", &json!({"ui": true}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:summary", "read:sensitive"]).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:genome"])).await?;
    let path = "/api/profiles/alex/genome";
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_visible(&r.json, "findings", "gene", "CYP2C19", "APOE", false);
    assert_eq!(r.json["locked"], json!([]));

    b.grant_sam("viewer", &["read:summary", "read:genome", "read:sensitive"])
        .await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_visible(&r.json, "findings", "gene", "CYP2C19", "APOE", true);
    Ok(())
}

async fn document_page(b: &Bg, doc: Uuid) -> R {
    document_page_with_text(b, doc, "LabNorte sampleword 97 mg/dL").await
}

async fn document_page_with_text(b: &Bg, doc: Uuid, text: &str) -> R {
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content, fts)
         values ($1, 1, 595, 842, true, $2, to_tsvector('simple', $2))",
    )
    .bind(doc)
    .bind(text)
    .execute(b.env.pool())
    .await?;
    Ok(())
}

/// What emergency access adds is used, and recorded, only where it shows something: a Dexcom source on
/// the inbox health list that only the emergency read:wearables shows records one use. A sensitive
/// document's import flags need read:sensitive and the document's scope from one source: an emergency
/// read:labs over an ordinary read:sensitive does not show them.
#[tokio::test]
async fn emergency_scopes_show_a_source_with_a_use_and_no_sensitive_flags_alone() -> R {
    let mut b = setup().await?;
    let dexcom = {
        let mut c = b.env.pool().acquire().await?;
        ownhealth_core::sources::create_source(
            &mut c,
            &ownhealth_core::sources::NewSource {
                profile_id: Some(b.alex_id()),
                poll_seconds: Some(900),
                ..ownhealth_core::sources::NewSource::new(b.env.fam().household_id, "dexcom", "Dexcom G7 de Alex")
            },
        )
        .await?
    };
    let doc = lab_document(&b).await?;
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1, \"unprojected\": 1}' where id = $1")
        .bind(doc)
        .execute(b.env.pool())
        .await?;
    b.grant_sam("viewer", &["read:summary", "read:sensitive"]).await?;
    let mut sam = b.sam().await?;
    let shows = |r: &Resp| {
        r.json
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["id"] == json!(dexcom))
    };
    let r = sam.get("/api/inboxes/health").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(!shows(&r), "without read:wearables: {:?}", r.json);

    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:wearables", "read:labs"]))
        .await?;
    let before = record_uses(&b, id).await?;
    let r = sam.get("/api/inboxes/health").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(shows(&r), "through emergency read:wearables: {:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1));

    let r = sam.get(&format!("/api/documents/{doc}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["flags"], json!({}), "{:?}", r.json);
    Ok(())
}

/// A mailbox source shows with read:labs or read:records. When the reader's ordinary read:labs already
/// shows it, an emergency read:records adds nothing, so the read records no use. Without the ordinary
/// read:labs, the emergency read:records is what shows it, and the read records one use.
#[tokio::test]
async fn a_source_the_ordinary_grant_already_shows_records_no_emergency_use() -> R {
    let mut b = setup().await?;
    let mailbox = {
        let mut c = b.env.pool().acquire().await?;
        ownhealth_core::sources::create_source(
            &mut c,
            &ownhealth_core::sources::NewSource {
                profile_id: Some(b.alex_id()),
                poll_seconds: Some(900),
                ..ownhealth_core::sources::NewSource::new(b.env.fam().household_id, "email", "Buzón de LabNorte")
            },
        )
        .await?
    };
    b.grant_sam("viewer", &["read:summary", "read:labs"]).await?;
    let mut sam = b.sam().await?;
    let shows = |r: &Resp| {
        r.json
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["id"] == json!(mailbox))
    };
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let before = record_uses(&b, id).await?;
    let r = sam.get("/api/inboxes/health").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(shows(&r), "through the ordinary read:labs: {:?}", r.json);
    assert_eq!(
        record_uses(&b, id).await?,
        before,
        "the emergency read:records was not needed"
    );

    b.grant_sam("viewer", &["read:summary"]).await?;
    let r = sam.get("/api/inboxes/health").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(shows(&r), "through the emergency read:records: {:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1));
    Ok(())
}

/// F-HEALTHONEBG: a source route records emergency use only for the sources it returns. Sam's
/// ordinary read:labs shows a mailbox of Alex's, and only her emergency read:wearables shows Alex's
/// Dexcom. Reading the mailbox's row records no use, nor does the registry, which lists only the
/// sources she manages; reading the Dexcom's row records one.
#[tokio::test]
async fn one_source_health_row_records_emergency_use_only_for_that_source() -> R {
    let mut b = setup().await?;
    let source = |kind: &'static str, label: &'static str| {
        let pool = b.env.pool().clone();
        let (household, alex) = (b.env.fam().household_id, b.alex_id());
        async move {
            let mut c = pool.acquire().await?;
            anyhow::Ok(
                ownhealth_core::sources::create_source(
                    &mut c,
                    &ownhealth_core::sources::NewSource {
                        profile_id: Some(alex),
                        poll_seconds: Some(900),
                        ..ownhealth_core::sources::NewSource::new(household, kind, label)
                    },
                )
                .await?,
            )
        }
    };
    let mailbox = source("email", "Buzón de LabNorte").await?;
    let dexcom = source("dexcom", "Dexcom G7 de Alex").await?;
    b.grant_sam("viewer", &["read:summary", "read:labs"]).await?;
    let mut sam = b.sam().await?;
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:wearables"]))
        .await?;
    let before = record_uses(&b, id).await?;
    let r = sam.get(&format!("/api/inboxes/{mailbox}/health")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["id"], json!(mailbox), "{:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, before, "the Dexcom was not returned");
    // the registry lists only the sources she manages: none here, so it reads none
    let r = sam.get("/api/inboxes").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(!r.json.to_string().contains(&dexcom.to_string()), "{:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, before, "the registry returned no source");
    let r = sam.get(&format!("/api/inboxes/{dexcom}/health")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1));
    Ok(())
}

/// CR-REVIEWBG: a review count that holds an item only emergency access shows is a read through the
/// request. Sam is a guardian with an ordinary read:records and an emergency read:wearables, and a
/// document of Alex's (read with read:records) holds a held activity value. The document's
/// `open_review`, the list's `open` and `/api/me`'s `review_open` count the item, and each read records
/// one use. With an ordinary read:wearables the document's and the list's counts record none, though
/// the request's read:genome is still emergency-only: the item does not need it. (`/api/me` lists each
/// profile's scopes, the emergency ones too, so it records a use whenever any is added; its count is
/// checked with no emergency scope left.)
#[tokio::test]
async fn review_counts_record_the_emergency_use_of_what_only_break_glass_shows() -> R {
    let mut b = setup().await?;
    let doc = document(&b, "other").await?;
    let profile = b.alex_id();
    {
        let mut observation = serde_json::to_value(lab(profile, "8000", false)?)?;
        observation["category"] = json!("activity");
        let mut conn = b.env.pool().acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(b.env.fam().household_id),
                profile_id: Some(profile),
                document_id: Some(doc),
                kind: "candidate_row".into(),
                payload: json!({"observation": observation, "src": {"kind": "manual", "profile_id": profile}}),
                ..Default::default()
            },
        )
        .await?;
    }
    b.grant_sam("guardian", &["read:summary", "read:records"]).await?;
    let mut sam = b.sam().await?;
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:wearables", "read:genome"]))
        .await?;
    let reads = [
        (format!("/api/documents/{doc}"), "open_review"),
        ("/api/review?profile=alex&limit=0".to_string(), "open"),
        ("/api/me".to_string(), "review_open"),
    ];
    for (path, key) in &reads {
        let before = record_uses(&b, id).await?;
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        assert_eq!(r.json[*key], json!(1), "{path}: {:?}", r.json);
        assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1), "{path}");
    }
    b.grant_sam("guardian", &["read:summary", "read:records", "read:wearables"])
        .await?;
    for (path, key) in &reads[..2] {
        let before = record_uses(&b, id).await?;
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        assert_eq!(r.json[*key], json!(1), "{path}: {:?}", r.json);
        assert_eq!(record_uses(&b, id).await?, before, "{path}: the own grant shows it");
    }
    b.grant_sam(
        "guardian",
        &["read:summary", "read:records", "read:wearables", "read:genome"],
    )
    .await?;
    let (path, key) = &reads[2];
    let before = record_uses(&b, id).await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    assert_eq!(r.json[*key], json!(1), "{path}: {:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, before, "{path}: the own grant shows it");
    Ok(())
}

async fn record_uses(b: &Bg, id: Uuid) -> anyhow::Result<(i64, i64)> {
    Ok((
        b.uses(id).await?,
        b.count(
            "select count(*) from notification_outbox where request_id = $1 and kind = 'break_glass.use'",
            id,
        )
        .await?,
    ))
}

async fn assert_use_and_fail_closed(b: &Bg, sam: &mut Client, id: Uuid, path: &str) -> R {
    assert_eq!(record_uses(b, id).await?, (1, 1));
    sqlx::raw_sql(
        "create function reject_round5_use() returns trigger language plpgsql as
         $$ begin raise exception 'cannot audit this use'; end $$;
         create trigger reject_round5_use before insert on audit_event
         for each row when (new.action = 'break_glass.use') execute function reject_round5_use();",
    )
    .execute(b.env.pool())
    .await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 500, "{:?}", r.json);
    assert_eq!(record_uses(b, id).await?, (1, 1));
    Ok(())
}

#[tokio::test]
async fn pgx_medicines_record_emergency_records_access() -> R {
    let mut b = setup().await?;
    seed_genome(&b).await?;
    seed_medications(&b).await?;
    b.grant_sam("viewer", &["read:genome"]).await?;
    let mut sam = b.sam().await?;
    let path = "/api/profiles/alex/genome";
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(r.json["pgx_grid"][0]["meds"].is_null());
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(
        r.json["pgx_grid"].to_string().contains("Atorvastatina"),
        "{:?}",
        r.json["pgx_grid"]
    );
    assert_use_and_fail_closed(&b, &mut sam, id, path).await
}

#[tokio::test]
async fn document_search_records_emergency_text_access() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page(&b, doc).await?;
    b.grant_sam("viewer", &["read:labs"]).await?;
    let mut sam = b.sam().await?;
    let path = "/api/profiles/alex/documents?q=sampleword";
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["items"], json!([]));
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:documents_text"]))
        .await?;
    assert_eq!(sam.get("/api/profiles/alex/documents").await?.status, 200);
    assert_eq!(record_uses(&b, id).await?, (0, 0));
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["items"][0]["id"], json!(doc));
    assert!(
        r.json["items"][0]["snippet"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("sampleword"))
    );
    assert_use_and_fail_closed(&b, &mut sam, id, path).await
}

#[tokio::test]
async fn empty_document_text_search_audits_emergency_access() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page(&b, doc).await?;
    b.grant_sam("viewer", &["read:labs"]).await?;
    let mut sam = b.sam().await?;
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:documents_text"]))
        .await?;
    let miss = sam.get("/api/profiles/alex/documents?q=unmatchedsyntheticword").await?;
    assert_eq!(miss.status, 200, "{:?}", miss.json);
    assert_eq!(miss.json["items"], json!([]));
    assert_eq!(
        record_uses(&b, id).await?,
        (1, 1),
        "a negative text search uses emergency access"
    );
    Ok(())
}

/// Opening a group whose lab is hidden (`name@provider`) looks at the groups behind it without
/// reading them: a lab group the answer leaves out records no emergency use.
#[tokio::test]
async fn opening_a_hidden_lab_group_records_only_what_it_shows() -> R {
    let mut b = setup().await?;
    let report = lab_document(&b).await?;
    let row = |category: &str, group: &str, value: &str| {
        ObservationIn::from_json(json!({
            "profile_id": b.alex_id(),
            "category": category,
            "printed_name": "Pulso X",
            "printed_value": value,
            "printed_unit": "/min",
            "value_num": value,
            "alias_group": group,
            "unit_ucum": "/min",
            "derivation_version": "test",
            "effective_at": "2025-09-14T08:00:00+00:00",
            "sensitivity": [],
        }))
    };
    let mut tx = b.env.pool().begin().await?;
    let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
    let mut from_report = row("laboratory", "pulso_x@labnorte", "70")?;
    from_report.document_id = Some(report);
    commit_observation(&mut tx, &from_report, &src, CommitOptions::new("person")).await?;
    let typed = row("vital-signs", "pulso_x@provider", "64")?;
    commit_observation(&mut tx, &typed, &src, CommitOptions::new("person")).await?;
    tx.commit().await?;
    b.grant_sam("viewer", &["read:vitals"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let before = b.uses(id).await?;
    let r = sam
        .get("/api/profiles/alex/observations?category=vital-signs&alias_group=pulso_x@provider")
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let values: Vec<&str> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["printed"]["value"].as_str())
        .collect();
    assert_eq!(values, ["64"], "{:?}", r.json);
    assert_eq!(b.uses(id).await?, before, "a lab group left out recorded emergency use");
    Ok(())
}

async fn seed_labs(b: &Bg) -> R {
    let mut tx = b.env.pool().begin().await?;
    let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
    commit_observation(
        &mut tx,
        &lab(b.alex_id(), "97", false)?,
        &src,
        CommitOptions::new("person"),
    )
    .await?;
    let mut sensitive = lab(b.alex_id(), "111", true)?;
    sensitive.effective_at += Duration::days(1);
    commit_observation(&mut tx, &sensitive, &src, CommitOptions::new("person")).await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn trend_keeps_sensitive_lab_points_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_labs(&b).await?;
    assert_scope_sources(
        &mut b,
        "read:labs",
        &["read:sensitive"],
        &[(
            "/api/profiles/alex/trend?code=ldl_c",
            "points",
            "printed",
            "97 mg/dL",
            "111 mg/dL",
        )],
    )
    .await
}

#[tokio::test]
async fn timeline_keeps_sensitive_lab_draws_on_their_own_scope_source() -> R {
    let mut b = setup().await?;
    seed_labs(&b).await?;
    assert_scope_sources(
        &mut b,
        "read:labs",
        &["read:sensitive"],
        &[(
            "/api/profiles/alex/timeline?types=lab",
            "events",
            "date",
            "2025-09-14",
            "2025-09-15",
        )],
    )
    .await
}

#[tokio::test]
async fn sensitive_document_content_needs_both_scopes_on_the_same_grant() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page(&b, doc).await?;
    let mut tx = b.env.pool().begin().await?;
    let mut observation = lab(b.alex_id(), "111", true)?;
    observation.document_id = Some(doc);
    let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
    commit_observation(&mut tx, &observation, &src, CommitOptions::new("person")).await?;
    tx.commit().await?;
    b.grant_sam("viewer", &["read:sensitive", "read:documents_text"])
        .await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    assert_eq!(sam.get(&format!("/api/documents/{doc}")).await?.status, 200);
    let content = [
        format!("/api/documents/{doc}/file"),
        format!("/api/documents/{doc}/pages/1.png"),
        format!("/api/documents/{doc}/pages/1/words"),
    ];
    for path in &content {
        let r = sam.get(path).await?;
        assert_eq!(
            (r.status.as_u16(), r.code()),
            (403, "insufficient_scope"),
            "{path}: {:?}",
            r.json
        );
    }
    b.grant_sam("viewer", &["read:labs", "read:sensitive", "read:documents_text"])
        .await?;
    for path in &content {
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    }
    Ok(())
}

#[tokio::test]
async fn bulk_review_skips_items_outside_the_ordinary_category_scope() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    let lab_row = candidate(&b, Some(doc)).await?;
    let records_row = {
        let mut conn = b.env.pool().acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(b.env.fam().household_id),
                profile_id: Some(b.alex_id()),
                document_id: Some(doc),
                kind: "candidate_row".into(),
                payload: json!({
                    "record": {"kind": "condition", "text": "Record from the report"},
                    "observation": lab(b.alex_id(), "98", false)?,
                    "src": {"kind": "manual", "profile_id": b.alex_id()},
                }),
                ..Default::default()
            },
        )
        .await?
    };
    b.grant_sam("guardian", &["read:labs"]).await?;
    let mut sam = b.sam().await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let path = "/api/review/bulk-accept";
    let body = json!({"document_id": doc});
    let r = sam.post(path, &body).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["accepted"], json!([lab_row]));
    assert_eq!(
        b.text("select status from review_item where id = $1", records_row)
            .await?,
        "open"
    );

    b.grant_sam("guardian", &["read:labs", "read:records"]).await?;
    let r = sam.post(path, &body).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["accepted"], json!([records_row]));
    Ok(())
}

/// A single accept checks the source document as bulk accept does: a lab row read from a document of
/// another type needs that document's scope on the reviewer's own grant.
#[tokio::test]
async fn single_review_needs_the_ordinary_scope_of_the_source_document() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:labs"]).await?;
    let doc = document(&b, "discharge").await?;
    let item = candidate(&b, Some(doc)).await?;
    let mut sam = b.sam().await?;
    let endpoint = format!("/api/review/{item}/accept");
    let r = sam.post(&endpoint, &json!({})).await?;
    assert_eq!(
        (r.status.as_u16(), r.code()),
        (403, "insufficient_scope"),
        "{:?}",
        r.json
    );
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let r = sam.post(&endpoint, &json!({})).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "break_glass"), "{:?}", r.json);
    let status = "select status from review_item where id = $1";
    assert_eq!(b.text(status, item).await?, "open");

    b.grant_sam("guardian", &["read:labs", "read:records"]).await?;
    let r = sam.post(&endpoint, &json!({})).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(b.text(status, item).await?, "accepted");
    Ok(())
}

/// An open row of the report `doc` for the test and time of [`candidate`], with `change` over its observation.
async fn second_row(b: &Bg, doc: Uuid, change: Value, src: Value) -> anyhow::Result<Uuid> {
    let mut observation = serde_json::to_value(lab(b.alex_id(), "98", false)?)?;
    if let (Value::Object(observation), Value::Object(change)) = (&mut observation, change) {
        observation.extend(change);
    }
    let mut conn = b.env.pool().acquire().await?;
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(b.env.fam().household_id),
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            kind: "candidate_row".into(),
            payload: json!({"observation": observation, "src": src}),
            ..Default::default()
        },
    )
    .await?)
}

/// An accept can ask that its row is the only one for its test and time. Emergency access only reads, so a second row
/// that only it shows refuses nothing, and no use of it is recorded. On the own grant the same row refuses the accept.
#[tokio::test]
async fn a_second_row_that_only_break_glass_shows_does_not_refuse_an_accept() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let doc = lab_document(&b).await?;
    let row = candidate(&b, Some(doc)).await?;
    let src = json!({"kind": "manual", "profile_id": b.alex_id()});
    let second = second_row(&b, doc, json!({"category": "activity"}), src).await?;
    let mut sam = b.sam().await?;
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:wearables"]))
        .await?;
    let list = sam.get(&format!("/api/review?document_id={doc}")).await?;
    assert_eq!(list.json["open"], 2, "the request shows it: {:?}", list.json);

    let before = record_uses(&b, id).await?;
    let alone = json!({"alone": true});
    let r = sam.post(&format!("/api/review/{row}/accept"), &alone).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, before);
    let status = "select status from review_item where id = $1";
    assert_eq!(b.text(status, second).await?, "open");

    b.grant_sam("guardian", &["read:summary", "read:labs", "read:wearables"])
        .await?;
    let row = candidate(&b, Some(doc)).await?;
    let r = sam.post(&format!("/api/review/{row}/accept"), &alone).await?;
    assert_eq!((r.status.as_u16(), r.code()), (409, "row_not_alone"), "{:?}", r.json);
    assert_eq!(b.text(status, row).await?, "open");
    Ok(())
}

/// The issuer of a row can need another right than the row. A second row that is not shown at all, emergency access or
/// not, is not read either: the accept records no use for its issuer.
#[tokio::test]
async fn the_issuer_of_a_hidden_second_row_records_no_use() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let doc = lab_document(&b).await?;
    let row = candidate(&b, Some(doc)).await?;
    let letter = issued_document(&b, "discharge", "GenLab", "2025-09-14").await?;
    let src = json!({"kind": "document_region", "profile_id": b.alex_id(), "document_id": letter,
        "label": "GenLab · 2025-09-14 · p1"});
    let second = second_row(&b, doc, json!({"sensitivity": ["sexual_health"]}), src).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let r = sam.get(&format!("/api/review/{second}")).await?;
    assert_eq!(r.status, 404, "{:?}", r.json);

    let before = record_uses(&b, id).await?;
    let r = sam
        .post(&format!("/api/review/{row}/accept"), &json!({"alone": true}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(record_uses(&b, id).await?, before);
    Ok(())
}

/// The review counts (`review_open` on `/api/me`, `open` in the list) hold only what the list shows: a
/// lab row is left out for a reviewer without read:labs, and counted once an open request adds it.
#[tokio::test]
async fn review_counts_hold_only_what_the_list_shows() -> R {
    let mut b = setup().await?;
    candidate(&b, None).await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let mut sam = b.sam().await?;
    let review = sam.get("/api/review").await?;
    assert_eq!(review.status, 200, "{:?}", review.json);
    assert_eq!(review.json["items"], json!([]), "{:?}", review.json);
    assert!(review.json.get("withheld").is_none(), "{:?}", review.json);
    assert_eq!(review.json["open"], 0, "{:?}", review.json);
    assert_eq!(sam.get("/api/me").await?.json["review_open"], 0);

    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let review = sam.get("/api/review").await?;
    assert_eq!(
        review.json["items"].as_array().map(Vec::len),
        Some(1),
        "{:?}",
        review.json
    );
    assert_eq!(review.json["open"], 1, "{:?}", review.json);
    assert_eq!(sam.get("/api/me").await?.json["review_open"], 1);
    Ok(())
}

#[tokio::test]
async fn round8_counting_held_studies_through_break_glass_records_a_use_with_no_page() -> R {
    let mut b = setup().await?;
    held_study(&b).await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let mut sam = b.sam().await?;
    let path = "/api/review?profile=alex&limit=0";
    let review = sam.get(path).await?;
    assert_eq!(review.status, 200, "{:?}", review.json);
    assert_eq!(review.json, json!({"items": [], "open": 0, "open_by_kind": {}}));

    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let before = record_uses(&b, id).await?;
    let review = sam.get(path).await?;
    assert_eq!(review.status, 200, "{:?}", review.json);
    assert_eq!(
        review.json,
        json!({"items": [], "open": 1, "open_by_kind": {"imaging_study": 1}})
    );
    let after = record_uses(&b, id).await?;
    assert_eq!(after, (before.0 + 1, before.1 + 1));

    b.grant_sam("guardian", &["read:summary", "read:records"]).await?;
    let review = sam.get(path).await?;
    assert_eq!(review.status, 200, "{:?}", review.json);
    assert_eq!(
        review.json,
        json!({"items": [], "open": 1, "open_by_kind": {"imaging_study": 1}})
    );
    assert_eq!(record_uses(&b, id).await?, after);
    Ok(())
}

/// History rows keep the sensitivity check of current rows: a correction that drops a condition's
/// sensitivity does not hand its sensitive first version to a reader without read:sensitive.
#[tokio::test]
async fn record_history_keeps_sensitive_versions_behind_read_sensitive() -> R {
    let mut b = setup().await?;
    let made = b
        .alex
        .post(
            "/api/profiles/alex/records/condition",
            &json!({"text": "Private condition", "onset": "2023-01-01", "sensitivity": ["mental_health"]}),
        )
        .await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    let id = made.json["id"].as_str().unwrap_or_default().to_string();
    let fixed = b
        .alex
        .post(
            &format!("/api/profiles/alex/records/condition/{id}/correct"),
            &json!({"text": "Plain condition", "onset": "2023-01-01", "sensitivity": []}),
        )
        .await?;
    assert_eq!(fixed.status, 201, "{:?}", fixed.json);
    let path = "/api/profiles/alex/records/condition?history=true";
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:summary", "read:records"]).await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_visible(&r.json, "items", "title", "Plain condition", "Private condition", false);
    b.grant_sam("viewer", &["read:summary", "read:records", "read:sensitive"])
        .await?;
    let r = sam.get(path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_visible(&r.json, "items", "title", "Plain condition", "Private condition", true);
    Ok(())
}

/// Emergency access only reads: an emergency grant row that holds read:records and read:sensitive
/// neither corrects nor removes a sensitive relative. The same grant as an ordinary one does.
#[tokio::test]
async fn an_emergency_grant_cannot_change_a_sensitive_relative() -> R {
    let mut b = setup().await?;
    let made = b
        .alex
        .post(
            "/api/profiles/alex/family",
            &json!({"relationship": "FTH", "display_name": "Sensitive relative", "sensitivity": ["mental_health"]}),
        )
        .await?;
    assert_eq!(made.status, 201, "{:?}", made.json);
    let id: Uuid = made.json["id"].as_str().unwrap_or_default().parse()?;
    b.grant_sam("guardian", &["read:summary", "read:records", "read:sensitive"])
        .await?;
    let emergency = |on: bool| {
        // an emergency grant row runs out (profile_grant's check)
        sqlx::query(
            "update profile_grant set break_glass = $3,
             expires_at = case when $3 then now() + interval '1 day' end
             where user_id = $1 and profile_id = $2",
        )
        .bind(b.env.user("sam"))
        .bind(b.alex_id())
        .bind(on)
        .execute(b.env.pool())
    };
    emergency(true).await?;
    let mut sam = b.sam().await?;
    let path = format!("/api/profiles/alex/family/{id}");
    let changed = json!({"relationship": "FTH", "display_name": "Changed", "sensitivity": ["mental_health"]});
    let r = sam.put(&path, &changed).await?;
    assert_eq!(r.status, 404, "{:?}", r.json);
    let r = sam.delete(&path).await?;
    assert_eq!(r.status, 403, "{:?}", r.json);
    let status = "select status from family_member where id = $1";
    assert_eq!(b.text(status, id).await?, "current");

    emergency(false).await?;
    let r = sam.delete(&path).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(b.text(status, id).await?, "retracted");
    Ok(())
}

/// A job row of `kind` for Alex, finished, naming the file it imported.
async fn alex_job(b: &Bg, kind: &str) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "insert into job (kind, payload, state, result) values ($1, $2, 'done', '{\"studies\": 1}'::jsonb) returning id",
    )
    .bind(kind)
    .bind(json!({"profile_id": b.alex_id().to_string(), "filename": "RIVERA-CD.zip"}))
    .fetch_one(b.env.pool())
    .await?)
}

/// A job row's `field` needs `scope`; when an open request supplies it, the read records one
/// break-glass use and one owner notice, whatever the job kind.
async fn job_read_through_break_glass(kind: &str, scope: &str, field: &str) -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary"]).await?;
    let job = alex_job(&b, kind).await?;
    let mut sam = b.sam().await?;
    let r = sam.get(&format!("/api/jobs?ids={job}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["jobs"][0]["id"], job, "{:?}", r.json);
    assert_eq!(r.json["jobs"][0].get(field), Some(&Value::Null), "{:?}", r.json);
    let id = b.open_for(b.env.user("sam"), &mut sam, json!([scope])).await?;
    let before = record_uses(&b, id).await?;
    let r = sam.get(&format!("/api/jobs?ids={job}")).await?;
    let after = record_uses(&b, id).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["jobs"][0]["id"], job, "{:?}", r.json);
    assert_ne!(r.json["jobs"][0][field], Value::Null, "{:?}", r.json);
    assert_eq!(
        after,
        (before.0 + 1, before.1 + 1),
        "{kind}: the read through the request records no use"
    );
    Ok(())
}

#[tokio::test]
async fn a_wearable_job_read_through_break_glass_records_a_use() -> R {
    job_read_through_break_glass("import.fit", "read:wearables", "result").await
}

#[tokio::test]
async fn a_dicom_job_read_through_break_glass_records_a_use() -> R {
    job_read_through_break_glass("import.dicom", "read:records", "filename").await
}

#[tokio::test]
async fn the_cancel_screen_reads_one_request_by_its_id_for_an_owner_only() -> R {
    let mut b = setup().await?;
    let named = b.name(b.carmen_id, json!({})).await?;
    assert_eq!(named.status, 200, "{:?}", named.json);
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    let views = "select count(*) from audit_event where tool = 'break_glass.owner_view' and profile_id = $1";
    let before = b.count(views, b.alex_id()).await?;
    let r = b.alex.get(&format!("/api/break-glass/requests/{id}")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["request"]["id"], json!(id));
    assert_eq!(r.json["request"]["status"], "requested");
    assert_eq!(r.json["request"]["contact"]["display_name"], "Carmen Ortega");
    assert_eq!(
        r.json["profile"],
        json!({"id": b.alex_id(), "slug": "alex", "display_name": "Alex Rivera"})
    );
    // one owner-view audit row on the profile that holds it, none on any other
    assert_eq!(b.count(views, b.alex_id()).await?, before + 1);
    let others = "select count(*) from audit_event where tool = 'break_glass.owner_view' and profile_id <> $1";
    assert_eq!(b.count(others, b.alex_id()).await?, 0);
    // who asked, a viewer of the profile and an id that does not exist all get the same 404
    let mut sam = b.sam().await?;
    for (who, id) in [(&mut carmen, id), (&mut sam, id), (&mut b.alex, Uuid::nil())] {
        let r = who.get(&format!("/api/break-glass/requests/{id}")).await?;
        assert_eq!((r.status.as_u16(), r.code()), (404, "unknown"), "{:?}", r.json);
    }
    Ok(())
}

#[tokio::test]
async fn an_owner_s_own_cancel_reaches_their_notices_as_read() -> R {
    let mut b = setup().await?;
    let named = b.name(b.carmen_id, json!({})).await?;
    assert_eq!(named.status, 200, "{:?}", named.json);
    let mut carmen = b.carmen().await?;
    let id = b.ask(&mut carmen).await?;
    let r = b
        .alex
        .post0(&format!("/api/profiles/alex/break-glass/requests/{id}/cancel"))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let n = b.alex.get("/api/notifications").await?;
    assert_eq!(n.status, 200, "{:?}", n.json);
    let read: Vec<(&str, bool)> = n.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| (i["kind"].as_str().unwrap_or_default(), !i["read_at"].is_null()))
        .collect();
    // the request is news to Alex; the cancel Alex made is in the history, read already
    assert_eq!(read, [("break_glass.cancel", true), ("break_glass.request", false)]);
    assert_eq!(n.json["unread"], 1);
    Ok(())
}

#[tokio::test]
async fn the_use_count_covers_every_read_and_unread_steps_outlast_the_window() -> R {
    let mut b = setup().await?;
    let mut carmen = b.carmen().await?;
    let request = b.open_for(b.carmen_id, &mut carmen, json!(["read:summary"])).await?;
    // an unread step older than every read, then more reads than the list holds
    sqlx::query(
        "insert into notification_outbox (user_id, profile_id, kind, request_id, created_at)
         values ($1, $2, 'break_glass.revoke', $3, now() - interval '1 day')",
    )
    .bind(b.env.user("alex"))
    .bind(b.alex_id())
    .bind(request)
    .execute(b.env.pool())
    .await?;
    sqlx::query(
        "insert into notification_outbox (user_id, profile_id, kind, request_id, created_at)
         select $1, $2, 'break_glass.use', $3, now() + i * interval '1 second'
         from generate_series(1, 220) as i",
    )
    .bind(b.env.user("alex"))
    .bind(b.alex_id())
    .bind(request)
    .execute(b.env.pool())
    .await?;
    let total = b
        .count(
            "select count(*) from notification_outbox where kind = 'break_glass.use' and request_id = $1",
            request,
        )
        .await?;
    assert!(total >= 220);
    let r = b.alex.get("/api/notifications").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let items = r.json["items"].as_array().expect("notification items array");
    assert!(items.iter().any(|n| n["kind"] == "break_glass.revoke"), "{items:?}");
    let last: String = b
        .text(
            "select to_char(max(created_at) at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS') \
             from notification_outbox where kind = 'break_glass.use' and request_id = $1",
            request,
        )
        .await?;
    let uses = r.json["uses"].as_array().expect("uses array");
    assert_eq!(uses.len(), 1, "{uses:?}");
    assert_eq!(uses[0]["request_id"], json!(request));
    assert_eq!(uses[0]["count"], total);
    assert_eq!(uses[0]["unread"], total);
    assert!(
        uses[0]["last_at"].as_str().unwrap_or_default().starts_with(&last),
        "{uses:?} {last}"
    );
    assert_eq!(uses[0]["profile"]["slug"], "alex");
    assert_eq!(
        uses[0]["contact"],
        json!({"user_id": b.carmen_id, "display_name": "Carmen Ortega"})
    );
    // once read, the count stays and nothing is news
    let read = b.alex.post("/api/notifications/read", &json!({})).await?;
    assert_eq!(read.status, 200, "{:?}", read.json);
    let r = b.alex.get("/api/notifications").await?;
    assert_eq!(r.json["uses"][0]["count"], total);
    assert_eq!(r.json["uses"][0]["unread"], 0);
    Ok(())
}

#[tokio::test]
async fn note_quotes_audit_emergency_document_scope() -> R {
    use ownhealth_core::provenance::create_src;

    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page_with_text(&b, doc, "Synthetic report excerpt").await?;
    let src = create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let note = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({
                "kind": "note", "body": "Synthetic visit note",
                "quotes": [{"src_id": src, "page_no": 1, "quoted_text": "Synthetic report excerpt"}],
            }),
        )
        .await?;
    assert_eq!(note.status, 201, "{:?}", note.json);
    let path = format!(
        "/api/profiles/alex/notes/{}",
        note.json["id"].as_str().expect("note id")
    );

    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:records", "read:documents_text"]).await?;
    let ordinary = sam.get(&path).await?;
    assert_eq!(ordinary.status, 200, "{:?}", ordinary.json);
    assert_eq!(ordinary.json["quotes"], json!([]));

    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let access = sam.get(&path).await?;
    assert_eq!(access.status, 200, "{:?}", access.json);
    assert_eq!(access.json["quotes"][0]["quoted_text"], "Synthetic report excerpt");
    assert_use_and_fail_closed(&b, &mut sam, id, &path).await
}

#[tokio::test]
async fn note_quote_writes_ignore_break_glass_document_grants() -> R {
    use ownhealth_core::provenance::create_src;

    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page_with_text(&b, doc, "Excerpt").await?;
    let src = create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let existing = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({"kind": "note", "body": "Synthetic baseline note"}),
        )
        .await?;
    assert_eq!(existing.status, 201, "{:?}", existing.json);
    let existing_id = existing.json["id"].as_str().expect("note id");

    let mut sam = b.sam().await?;
    b.grant_sam("caregiver", &["read:records", "read:documents_text"])
        .await?;
    let _bg = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;

    let missing_payload = json!({
        "kind": "note", "body": "Synthetic quote write",
        "quotes": [{"src_id": "src_neverexisted", "page_no": 1, "quoted_text": "Excerpt"}]
    });
    let bg_payload = json!({
        "kind": "note", "body": "Synthetic quote write",
        "quotes": [{"src_id": src, "page_no": 1, "quoted_text": "Excerpt"}]
    });

    let missing = sam.post("/api/profiles/alex/notes", &missing_payload).await?;
    let created = sam.post("/api/profiles/alex/notes", &bg_payload).await?;
    assert_eq!(missing.status, 404, "{:?}", missing.json);
    assert_eq!(created.status, missing.status, "{:?}", created.json);
    assert_eq!(created.json, missing.json);

    let mut corr_missing = missing_payload;
    corr_missing["reason"] = json!("Synthetic correction");
    let mut corr_bg = bg_payload;
    corr_bg["reason"] = json!("Synthetic correction");
    let corr_path = format!("/api/profiles/alex/notes/{existing_id}/correct");
    let missing_corr = sam.post(&corr_path, &corr_missing).await?;
    let bg_corr = sam.post(&corr_path, &corr_bg).await?;
    assert_eq!(missing_corr.status, 404, "{:?}", missing_corr.json);
    assert_eq!(bg_corr.status, missing_corr.status, "{:?}", bg_corr.json);
    assert_eq!(bg_corr.json, missing_corr.json);

    b.grant_sam("caregiver", &["read:records", "read:labs", "read:documents_text"])
        .await?;
    let ordinary = sam.post(&corr_path, &corr_bg).await?;
    assert_eq!(ordinary.status, 201, "{:?}", ordinary.json);
    assert_eq!(ordinary.json["quotes"][0]["quoted_text"], "Excerpt");
    Ok(())
}

#[tokio::test]
async fn cr287_emergency_lab_access_cannot_authorize_correcting_a_quoted_note() -> R {
    use ownhealth_core::provenance::create_src;

    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page_with_text(&b, doc, "Synthetic lab excerpt").await?;
    let src = create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let note = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({
                "kind": "note", "body": "Synthetic note",
                "quotes": [{"src_id": src, "page_no": 1, "quoted_text": "Synthetic lab excerpt"}]
            }),
        )
        .await?;
    assert_eq!(note.status, 201, "{:?}", note.json);
    let path = format!(
        "/api/profiles/alex/notes/{}",
        note.json["id"].as_str().expect("note id")
    );

    let mut sam = b.sam().await?;
    b.grant_sam("caregiver", &["read:records", "read:documents_text"])
        .await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let emergency_read = sam.get(&path).await?;
    assert_eq!(emergency_read.status, 200, "{:?}", emergency_read.json);
    assert_eq!(emergency_read.json["quotes"][0]["quoted_text"], "Synthetic lab excerpt");

    let correction = format!("{path}/correct");
    let input = json!({"kind": "note", "body": "Updated synthetic note", "reason": "Update synthetic note"});
    let denied = sam.post(&correction, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "insufficient_scope"),
        "{:?}",
        denied.json
    );

    b.grant_sam("caregiver", &["read:records", "read:labs", "read:documents_text"])
        .await?;
    let accepted = sam.post(&correction, &input).await?;
    assert_eq!(accepted.status, 201, "{:?}", accepted.json);
    assert_eq!(accepted.json["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn note_genome_quotes_need_a_fresh_browser_session() -> R {
    let mut b = setup().await?;
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    let mut quotes = Vec::new();
    for (kind, text) in [
        ("genomics", "Synthetic genome excerpt"),
        ("other", "Synthetic record excerpt"),
    ] {
        let mut bytes = include_bytes!("../../ownhealth-core/tests/fixtures/demo-report.pdf").to_vec();
        bytes.extend_from_slice(format!("\n% Synthetic {kind} fixture\n").as_bytes());
        let profile = b.alex_id();
        let sha = b.env.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
        let doc = create_document(
            &mut *b.env.pool().acquire().await?,
            &NewDocument {
                doc_type: Some(kind),
                pages: Some(1),
                ..NewDocument::upload(
                    b.env.fam().household_id,
                    Some(profile),
                    &sha,
                    "application/pdf",
                    bytes.len() as i64,
                )
            },
        )
        .await?
        .id;
        document_page_with_text(&b, doc, text).await?;
        let src = ownhealth_core::provenance::create_src(
            &mut *b.env.pool().acquire().await?,
            &SrcIn {
                profile_id: Some(b.alex_id()),
                document_id: Some(doc),
                page_no: Some(1),
                bbox: Some([0.1, 0.2, 0.8, 0.3]),
                ..SrcIn::new("document_region")
            },
        )
        .await?;
        quotes.push(json!({"src_id": src, "page_no": 1, "quoted_text": text}));
    }
    let payload = json!({"kind": "note", "body": "Synthetic note", "quotes": quotes});
    let notes = "/api/profiles/alex/notes";
    let created = b.alex.post(notes, &payload).await?;
    assert_eq!(created.status, 201, "{:?}", created.json);
    let path = format!("{notes}/{}", created.json["id"].as_str().expect("note id"));
    let fresh = b.alex.get(&path).await?;
    assert_eq!(fresh.status, 200, "{:?}", fresh.json);
    assert_eq!(fresh.json["quotes"][0]["quoted_text"], "Synthetic genome excerpt");
    assert_eq!(fresh.json["quotes"][1]["quoted_text"], "Synthetic record excerpt");

    let mut stale_session = b.env.stale(b.env.user("alex")).await?;
    let stale = stale_session.get(&path).await?;
    assert_eq!(stale.status, 200, "{:?}", stale.json);
    let quotes = stale.json["quotes"].as_array().expect("quotes");
    assert_eq!(quotes.len(), 1, "{:?}", stale.json);
    assert_eq!(quotes[0]["quoted_text"], "Synthetic record excerpt");
    assert_eq!(quotes[0]["position"], 0);
    let list = stale_session.get(notes).await?;
    assert_eq!(list.json["items"][0]["quote_count"], 1);
    let denied = stale_session.post(notes, &payload).await?;
    assert_eq!(denied.status, 403, "{:?}", denied.json);
    assert_eq!(denied.json["detail"]["code"], "step_up_required");

    // A stale session sees only the record excerpt; its correction must not drop the genome one unseen.
    let correct = format!("{path}/correct");
    let record_only = json!({
        "kind": "note", "body": "Synthetic note", "reason": "Synthetic correction",
        "quotes": [payload["quotes"][1].clone()]
    });
    let dropped = stale_session.post(&correct, &record_only).await?;
    assert_eq!(dropped.status, 403, "{:?}", dropped.json);
    assert_eq!(dropped.json["detail"]["code"], "step_up_required");
    let still = b.alex.get(&path).await?;
    assert_eq!(still.status, 200, "{:?}", still.json);
    assert_eq!(still.json["quotes"].as_array().expect("quotes").len(), 2);
    // After confirming, the owner may drop it on purpose.
    let chosen = b.alex.post(&correct, &record_only).await?;
    assert_eq!(chosen.status, 201, "{:?}", chosen.json);
    assert_eq!(chosen.json["quotes"].as_array().expect("quotes").len(), 1);
    Ok(())
}

#[tokio::test]
async fn document_list_audits_emergency_categories_only_for_returned_rows() -> R {
    let mut b = setup().await?;
    let record_doc = document(&b, "other").await?;
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:records"]).await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:genome"])).await?;

    let base = "/api/profiles/alex/documents";
    let before = record_uses(&b, id).await?;
    let r = sam.get(base).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["items"][0]["id"], json!(record_doc));
    assert_eq!(record_uses(&b, id).await?, before, "no genomic document exists");

    seed_genome(&b).await?;
    let genome_doc: Uuid =
        sqlx::query_scalar("select id from document where profile_id = $1 and doc_type = 'genomics'")
            .bind(b.alex_id())
            .fetch_one(b.env.pool())
            .await?;
    let r = sam.get(&format!("{base}?type=other")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["items"][0]["id"], json!(record_doc));
    assert_eq!(record_uses(&b, id).await?, before, "type excluded the genomic document");

    let r = sam.get(&format!("{base}?type=genomics")).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["items"][0]["id"], json!(genome_doc));
    assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1));
    Ok(())
}

#[tokio::test]
async fn imported_genome_facts_require_permission_for_unfiltered_content() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::documents::file_opens;
    use ownhealth_core::provenance::create_src;

    let mut b = setup().await?;
    seed_genome(&b).await?;
    let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1 and doc_type = 'genomics'")
        .bind(b.alex_id())
        .fetch_one(b.env.pool())
        .await?;
    let metadata = format!("/api/documents/{doc}");
    let file = format!("{metadata}/file");
    let r = b
        .alex
        .post("/api/profiles/alex/genome/consent", &json!({"ui": true}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:genome"]).await?;
    assert_eq!(
        sam.get("/api/profiles/alex/documents").await?.json["items"][0]["id"],
        json!(doc)
    );
    assert_eq!(sam.get(&metadata).await?.status, 200);
    let status = sam.get(&file).await?.status;
    let mut c = b.env.pool().acquire().await?;
    let principal = Principal::session(b.env.user("sam"), b.env.fam().household_id);
    let perm = effective_permission(&mut c, &principal, b.alex_id()).await?;
    let opens = file_opens(&mut c, &perm, doc).await?;
    assert_eq!(
        (status.as_u16(), opens),
        (403, false),
        "the ordinary genome scope cannot download the original"
    );
    drop(c);

    document_page(&b, doc).await?;
    b.grant_sam("viewer", &["read:genome", "read:documents_text"]).await?;
    let search = sam.get("/api/profiles/alex/documents?q=sampleword").await?;
    assert_eq!(search.status, 200, "{:?}", search.json);
    assert_eq!(search.json["items"], json!([]), "unfiltered page text must not match");

    b.grant_sam("viewer", &["read:summary", "read:sensitive"]).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:genome"])).await?;
    assert_eq!(sam.get(&metadata).await?.status, 200);
    assert_eq!(
        sam.get(&file).await?.status,
        403,
        "emergency genome access cannot download the original"
    );

    b.grant_sam("viewer", &["read:genome", "read:sensitive"]).await?;
    assert_eq!(
        sam.get(&file).await?.status,
        403,
        "whole-file access also needs read:genome_raw"
    );
    b.grant_sam("viewer", &["read:genome", "read:genome_raw", "read:sensitive"])
        .await?;
    let r = b
        .alex
        .post("/api/profiles/alex/genome/consent", &json!({"ui": false}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(
        sam.get(&file).await?.status,
        403,
        "the profile has not enabled sensitive genome reads"
    );
    let r = b
        .alex
        .post("/api/profiles/alex/genome/consent", &json!({"ui": true}))
        .await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let mut stale_session = b.env.login(b.env.user("sam"), false, "passkey").await?;
    let stale = stale_session.get(&file).await?;
    assert_eq!((stale.status.as_u16(), stale.code()), (403, "step_up_required"));
    b.grant_sam(
        "viewer",
        &[
            "read:genome",
            "read:genome_raw",
            "read:sensitive",
            "read:documents_text",
        ],
    )
    .await?;
    let page_query = "/api/profiles/alex/documents?q=sampleword";
    let results = stale_session.get(page_query).await?;
    assert_eq!(results.status, 200);
    assert_eq!(results.json["items"], json!([]), "page text requires fresh step-up");
    let metadata_search = stale_session.get("/api/profiles/alex/documents?q=genome-facts").await?;
    assert_eq!(metadata_search.status, 200);
    assert_eq!(metadata_search.json["items"][0]["id"], json!(doc));
    assert!(metadata_search.json["items"][0]["snippet"].is_null());
    let fresh_search = sam.get(page_query).await?;
    assert_eq!(fresh_search.status, 200);
    assert_eq!(fresh_search.json["items"][0]["id"], json!(doc));
    assert!(fresh_search.json["items"][0]["snippet"]["text"].as_str().is_some());

    let src = create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    // A visible finding keeps its provenance visible even when page contents are withheld.
    sqlx::query(
        "insert into genome_finding (profile_id, dataset_id, fact_id, category, evidence, confidence, \
         sensitive, adult_onset, src_id, fact) \
         select profile_id, id, 'f_f000000000000001', 'pgx', 'E1', 'high', false, false, $1, '{}' \
         from genome_dataset where profile_id = $2",
    )
    .bind(&src)
    .bind(b.alex_id())
    .execute(b.env.pool())
    .await?;
    let source = format!("/api/sources/{src}?include_text=true");
    let stale_source = stale_session.get(&source).await?;
    assert_eq!(stale_source.status, 200, "{:?}", stale_source.json);
    assert!(stale_source.json["text"].is_null());
    assert_eq!(stale_source.json["content_withheld"], "step_up_required");
    let fresh_source = sam.get(&source).await?;
    assert_eq!(fresh_source.status, 200, "{:?}", fresh_source.json);
    assert!(fresh_source.json["text"]["text"].as_str().is_some());

    let allowed = sam.get(&file).await?;
    assert_eq!(allowed.status, 200, "{:?}", allowed.json);
    let original: Value = serde_json::from_slice(&allowed.bytes)?;
    assert!(original["subject"]["fingerprint"]["genotypes"].as_str().is_some());
    assert!(fresh_source.json["content_withheld"].is_null());
    assert_eq!(
        b.alex
            .post("/api/profiles/alex/genome/consent", &json!({"ui": false}))
            .await?
            .status,
        200
    );
    let consent_off = stale_session.get(&format!("/api/sources/{src}")).await?;
    assert_eq!(consent_off.status, 200);
    assert_eq!(consent_off.json["content_withheld"], "consent_required");
    assert!(consent_off.json["text"].is_null());
    assert_eq!(
        b.alex
            .post("/api/profiles/alex/genome/consent", &json!({"ui": true}))
            .await?
            .status,
        200
    );
    sqlx::query("update profile set birth_date = current_date - interval '10 years' where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    assert_eq!(
        sam.get(&file).await?.status,
        403,
        "the original can contain findings withheld for minors"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_note_audits_emergency_linked_record_handles() -> R {
    use ownhealth_core::provenance::create_src;

    let mut b = setup().await?;
    let profile = b.alex_id();
    let src = create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(profile),
            ..SrcIn::manual(Some(b.env.user("alex")))
        },
    )
    .await?;
    let mut linked_notes = Vec::new();
    for sensitivity in [vec![], vec!["mental_health"]] {
        let pair: (Uuid, Uuid) = sqlx::query_as(
            "with visit as (
                insert into encounter (profile_id, src_id, sensitivity, fhir)
                values ($1, $2, $3, '{}'::jsonb) returning id
             )
             insert into note (profile_id, kind, author_kind, body, src_id, visit_id)
             select $1, 'journal', 'person', 'Synthetic linked note', $2, visit.id from visit
             returning visit_id, id",
        )
        .bind(profile)
        .bind(&src)
        .bind(&sensitivity)
        .fetch_one(b.env.pool())
        .await?;
        linked_notes.push(pair);
    }
    let [(visit, note), (_, sensitive_note)] = linked_notes[..] else {
        anyhow::bail!("expected two linked notes");
    };
    let path = format!("/api/profiles/alex/notes/{note}");
    let list = format!("/api/profiles/alex/notes?kind=journal&visit_id={visit}");
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:summary"]).await?;
    let ordinary = sam.get(&path).await?;
    assert_eq!(ordinary.status, 200, "{:?}", ordinary.json);
    assert_eq!(ordinary.json["visit_id"], Value::Null);
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    for (endpoint, is_list) in [(&*path, false), (&*list, true)] {
        let before = record_uses(&b, id).await?;
        let r = sam.get(endpoint).await?;
        assert_eq!(r.status, 200, "{:?}", r.json);
        let row = if is_list { &r.json["items"][0] } else { &r.json };
        assert_eq!(row["visit_id"], json!(visit));
        assert_eq!(record_uses(&b, id).await?, (before.0 + 1, before.1 + 1), "{endpoint}");
    }
    let before = record_uses(&b, id).await?;
    let hidden = sam.get(&format!("/api/profiles/alex/notes/{sensitive_note}")).await?;
    assert_eq!(hidden.status, 200, "{:?}", hidden.json);
    assert_eq!(hidden.json["visit_id"], Value::Null);
    assert_eq!(record_uses(&b, id).await?, before);
    Ok(())
}

#[tokio::test]
async fn cr287_source_uses_browser_genome_consent() -> R {
    let mut b = setup().await?;
    seed_genome(&b).await?;
    let src: String = sqlx::query_scalar(
        "select src_id from genome_finding where profile_id = $1 and gene = 'APOE' and sensitive limit 1",
    )
    .bind(b.alex_id())
    .fetch_one(b.env.pool())
    .await?;
    let path = format!("/api/sources/{src}");
    for (ui, agents, expected) in [(true, false, 200), (false, true, 404)] {
        let consent = b
            .alex
            .post(
                "/api/profiles/alex/genome/consent",
                &json!({"ui": ui, "agents": agents}),
            )
            .await?;
        assert_eq!(consent.status, 200, "{:?}", consent.json);
        let response = b.alex.get(&path).await?;
        assert_eq!(response.status, expected, "{:?}", response.json);
    }
    Ok(())
}

#[tokio::test]
async fn cr287_empty_text_search_audits_the_emergency_document_category() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    document_page(&b, doc).await?;
    b.grant_sam("viewer", &["read:records", "read:documents_text"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let miss = "/api/profiles/alex/documents?q=unmatchedsyntheticword";

    let filtered = sam.get(&format!("{miss}&type=other")).await?;
    assert_eq!(filtered.status, 200, "{:?}", filtered.json);
    assert_eq!(record_uses(&b, id).await?, (0, 0));

    let response = sam.get(miss).await?;
    assert_eq!(response.status, 200, "{:?}", response.json);
    assert_eq!(response.json["items"], json!([]));
    assert_eq!(record_uses(&b, id).await?, (1, 1));

    b.grant_sam("viewer", &["read:records"]).await?;
    let filename_only = sam.get(miss).await?;
    assert_eq!(filename_only.status, 200, "{:?}", filename_only.json);
    assert_eq!(filename_only.json["items"], json!([]));
    assert_eq!(record_uses(&b, id).await?, (1, 1));
    Ok(())
}

#[tokio::test]
async fn cr287_ordinary_directive_reads_record_emergency_access() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::{break_glass, private_records};

    let mut b = setup().await?;
    let root = "/api/profiles/alex/directives";
    let directive = b
        .alex
        .post(root, &json!({"title":"Preference", "body":"Synthetic directive"}))
        .await?;
    assert_eq!(directive.status, 201, "{:?}", directive.json);
    let directive_id: Uuid = serde_json::from_value(directive.json["id"].clone())?;
    let mut sam = b.sam().await?;
    b.grant_sam("viewer", &["read:summary"]).await?;
    let user = b.env.user("sam");
    let id = b.open_for(user, &mut sam, json!(["read:records"])).await?;

    let pool = b.env.pool();
    for (index, operation) in ["list", "detail", "history"].into_iter().enumerate() {
        let (count, recorder) = break_glass::recording(async {
            break_glass::arm(user, pool.clone(), operation.into());
            let mut conn = pool.acquire().await?;
            let principal = Principal::session(user, b.env.fam().household_id);
            let perm = effective_permission(&mut conn, &principal, b.alex_id()).await?;
            assert!(perm.has("read:records"));
            assert!(!perm.may_read_sensitive("read:records"));
            let count = match operation {
                "list" => {
                    private_records::list_directives(&mut conn, &perm, &private_records::DirectiveListFilter::default())
                        .await?
                        .len()
                }
                "detail" => usize::from(
                    private_records::get_directive(&mut conn, &perm, directive_id)
                        .await?
                        .is_some(),
                ),
                _ => private_records::directive_history(&mut conn, &perm, directive_id)
                    .await?
                    .len(),
            };
            Ok::<usize, ownhealth_core::Error>(count)
        })
        .await;
        assert_eq!(count?, 1, "{operation}");
        assert_eq!(break_glass::flush(&recorder).await?, 1, "{operation}");
        let total = i64::try_from(index + 1)?;
        assert_eq!(record_uses(&b, id).await?, (total, total), "{operation}");
    }
    Ok(())
}

async fn cr287_note_with_genome_quote(b: &mut Bg, kind: &str) -> anyhow::Result<Value> {
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    seed_genome(b).await?;
    let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1 and doc_type = 'genomics'")
        .bind(b.alex_id())
        .fetch_one(b.env.pool())
        .await?;
    document_page(b, doc).await?;
    let src = ownhealth_core::provenance::create_src(
        &mut *b.env.pool().acquire().await?,
        &SrcIn {
            profile_id: Some(b.alex_id()),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.2, 0.8, 0.3]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let response = b
        .alex
        .post(
            "/api/profiles/alex/notes",
            &json!({
                "kind": kind, "body": "Synthetic note",
                "quotes": [{"src_id": src, "page_no": 1, "quoted_text": "sampleword"}]
            }),
        )
        .await?;
    assert_eq!(response.status, 201, "{:?}", response.json);
    Ok(response.json)
}

#[tokio::test]
async fn cr287_current_state_replacement_protects_the_predecessor_quote() -> R {
    let mut b = setup().await?;
    let original = cr287_note_with_genome_quote(&mut b, "current_state").await?;
    let root = "/api/profiles/alex/notes";
    let path = format!("{root}/{}", original["id"].as_str().expect("note id"));
    let input = json!({
        "kind": "current_state", "body": "Updated synthetic note", "supersedes": original["id"]
    });
    let mut stale = b.env.stale(b.env.user("alex")).await?;
    let denied = stale.post(root, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "step_up_required"),
        "{:?}",
        denied.json
    );
    let preserved = b.alex.get(&path).await?;
    assert_eq!(preserved.json["status"], "current");
    assert_eq!(preserved.json["quotes"].as_array().map(Vec::len), Some(1));

    let updated = b.alex.post(root, &input).await?;
    assert_eq!(updated.status, 201, "{:?}", updated.json);
    assert_eq!(updated.json["supersedes"], original["id"]);
    assert_eq!(updated.json["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn cr287_fresh_correction_can_remove_the_last_genome_quote() -> R {
    let mut b = setup().await?;
    let original = cr287_note_with_genome_quote(&mut b, "note").await?;
    let path = format!(
        "/api/profiles/alex/notes/{}/correct",
        original["id"].as_str().expect("note id")
    );
    let input = json!({"kind": "note", "body": "Updated synthetic note", "reason": "Remove quote", "quotes": []});
    let mut stale = b.env.stale(b.env.user("alex")).await?;
    let denied = stale.post(&path, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "step_up_required"),
        "{:?}",
        denied.json
    );
    let updated = b.alex.post(&path, &input).await?;
    assert_eq!(updated.status, 201, "{:?}", updated.json);
    assert_eq!(updated.json["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn cr287_fresh_session_cannot_correct_a_hidden_genome_quote() -> R {
    check_hidden_genome_quote_replacement("note").await
}

#[tokio::test]
async fn cr287_fresh_session_cannot_replace_a_hidden_current_state_quote() -> R {
    check_hidden_genome_quote_replacement("current_state").await
}

async fn check_hidden_genome_quote_replacement(kind: &str) -> R {
    let mut b = setup().await?;
    let original = cr287_note_with_genome_quote(&mut b, kind).await?;
    let root = "/api/profiles/alex/notes";
    let path = format!("{root}/{}", original["id"].as_str().expect("note id"));
    let (write_path, input) = if kind == "note" {
        (
            format!("{path}/correct"),
            json!({
                "kind": kind, "body": "Updated synthetic note", "reason": "Synthetic edit", "quotes": []
            }),
        )
    } else {
        (
            root.to_string(),
            json!({
                "kind": kind, "body": "Updated synthetic note", "supersedes": original["id"], "quotes": []
            }),
        )
    };

    sqlx::query("update profile set genome_sensitive_ui = false where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    let hidden = b.alex.get(&path).await?;
    assert_eq!(hidden.status, 200, "{:?}", hidden.json);
    assert_eq!(hidden.json["quotes"], json!([]));
    let denied = b.alex.post(&write_path, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "insufficient_scope"),
        "{kind}: {:?}",
        denied.json
    );
    let mut stale = b.env.stale(b.env.user("alex")).await?;
    let denied = stale.post(&write_path, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "insufficient_scope"),
        "{:?}",
        denied.json
    );

    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    sqlx::query("update profile set birth_date = current_date - interval '10 years' where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    let denied = b.alex.post(&write_path, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "insufficient_scope"),
        "{:?}",
        denied.json
    );
    sqlx::query("update profile set birth_date = '1979-05-14' where id = $1")
        .bind(b.alex_id())
        .execute(b.env.pool())
        .await?;
    b.grant_sam("guardian", &["read:records", "read:genome", "read:documents_text"])
        .await?;
    let mut sam = b.sam().await?;
    let denied = sam.post(&write_path, &input).await?;
    assert_eq!(
        (denied.status.as_u16(), denied.code()),
        (403, "insufficient_scope"),
        "{:?}",
        denied.json
    );
    let original = b.alex.get(&path).await?;
    assert_eq!(original.json["status"], "current");
    assert_eq!(original.json["quotes"].as_array().map(Vec::len), Some(1));
    let updated = b.alex.post(&write_path, &input).await?;
    assert_eq!(updated.status, 201, "{:?}", updated.json);
    assert_eq!(updated.json["quotes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn cr287_review_accept_authorizes_the_refreshed_proposal() -> R {
    check_proposal_accept_after_refresh(true).await
}

#[tokio::test]
async fn cr287_review_accept_uses_original_after_refresh_rollback() -> R {
    check_proposal_accept_after_refresh(false).await
}

async fn check_proposal_accept_after_refresh(commit_refresh: bool) -> R {
    ownhealth_mcp::register();
    let b = setup().await?;
    seed_genome(&b).await?;
    let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1 and doc_type = 'genomics'")
        .bind(b.alex_id())
        .fetch_one(b.env.pool())
        .await?;
    b.grant_sam("caregiver", &["read:records", "read:labs"]).await?;
    let mut sam = b.sam().await?;
    let payload = |doc: Option<Uuid>| {
        json!({
            "kind": "observations",
            "payload": {},
            "rows": [{
                "input": {"page": 1},
                "bbox": doc.map(|_| [10, 10, 20, 20]),
                "observation": {
                    "profile_id": b.alex_id(), "document_id": doc, "printed_name": "Ferritin",
                    "printed_value": "9", "alias_group": "ferritin", "derivation_version": "synthetic",
                    "effective_at": "2026-11-03T00:00:00Z"
                }
            }]
        })
    };
    let proposal = ReviewItemIn {
        household_id: Some(b.env.fam().household_id),
        profile_id: Some(b.alex_id()),
        kind: "agent_proposal".into(),
        payload: payload(None),
        ..Default::default()
    };
    let mut conn = b.env.pool().acquire().await?;
    let control = create_item(&mut conn, &proposal).await?;
    let item = create_item(&mut conn, &proposal).await?;
    drop(conn);

    let accepted = sam.post(&format!("/api/review/{control}/accept"), &json!({})).await?;
    assert_eq!(accepted.status, 200, "{:?}", accepted.json);
    assert_eq!(accepted.json["status"], "accepted");
    assert_eq!(accepted.json["result_ids"].as_array().map(Vec::len), Some(1));

    let mut refresh = b.env.pool().begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *refresh)
        .await?;
    // Hold the same uncommitted update a grounding retry makes on an open item.
    sqlx::query("update review_item set document_id = $1, payload = $2 where id = $3")
        .bind(doc)
        .bind(payload(Some(doc)))
        .bind(item)
        .execute(&mut *refresh)
        .await?;
    let accepting = tokio::spawn(async move { sam.post(&format!("/api/review/{item}/accept"), &json!({})).await });
    let blocked = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select from pg_stat_activity where datname = current_database() \
                 and query like 'select %from review_item%for update%' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(b.env.pool())
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    if commit_refresh {
        refresh.commit().await?;
    } else {
        refresh.rollback().await?;
    }
    blocked??;
    let result = accepting.await??;
    if commit_refresh {
        assert_eq!(
            (result.status.as_u16(), result.code()),
            (403, "insufficient_scope"),
            "{:?}",
            result.json
        );
        assert_eq!(
            b.text("select status from review_item where id = $1", item).await?,
            "open"
        );
        assert_eq!(
            b.count("select count(*) from observation where document_id = $1", doc)
                .await?,
            0
        );
    } else {
        assert_eq!(result.status, 200, "{:?}", result.json);
        assert_eq!(result.json["status"], "accepted");
        let ids = result.json["result_ids"].as_array().expect("result ids");
        assert_eq!(ids.len(), 1);
        let observation_id: Uuid = ids[0].as_str().expect("observation id").parse()?;
        let observation: (Uuid, String, String, Option<Uuid>) = sqlx::query_as(
            "select profile_id, printed_name, printed_value, document_id from observation where id = $1",
        )
        .bind(observation_id)
        .fetch_one(b.env.pool())
        .await?;
        assert_eq!(observation, (b.alex_id(), "Ferritin".into(), "9".into(), None));
    }
    Ok(())
}

#[tokio::test]
async fn hidden_shared_pedigree_links_do_not_use_emergency_scope() -> R {
    use ownhealth_core::family::{MemberIn, ancestors, get};
    let mut bg = setup().await?;
    bg.grant_sam("viewer", &["read:records"]).await?;
    let mut sam = bg.sam().await?;
    let sam_id = bg.env.user("sam");
    let emergency = bg.open_for(sam_id, &mut sam, json!(["read:records"])).await?;
    // The normal setup refuses sensitive emergency scopes. Inject that state in this disposable DB
    // to exercise the shared-record filter even when the emergency permission can see the candidate.
    sqlx::query("alter table break_glass_request drop constraint break_glass_request_categories_check")
        .execute(bg.env.pool())
        .await?;
    sqlx::query("update break_glass_request set categories = categories || array['read:sensitive'] where id = $1")
        .bind(emergency)
        .execute(bg.env.pool())
        .await?;
    let alex = bg.alex_id();
    let sams_profile = bg.env.profile("sam");
    let src = |profile| {
        SrcRef::New(SrcIn {
            profile_id: Some(profile),
            ..SrcIn::manual(None)
        })
    };
    let mut conn = bg.env.pool().acquire().await?;
    let mut ordinary = MemberIn::new(alex, "GGRFTH");
    ordinary.deceased = true;
    ordinary.display_name = Some("Marl Fenreach".into());
    let ordinary = ancestors::create(&mut conn, &ordinary, &src(alex), "person", Some(bg.env.user("alex"))).await?;
    let mut sensitive = MemberIn::new(sams_profile, "GGRMTH");
    sensitive.deceased = true;
    sensitive.display_name = Some("Ona Fenreach".into());
    sensitive.sensitivity = vec!["mental_health".into()];
    let sensitive = ancestors::create(&mut conn, &sensitive, &src(sams_profile), "person", Some(sam_id)).await?;
    let sensitive = get(&mut conn, sensitive.id).await?.expect("shared relative");
    drop(conn);
    let before = bg.uses(emergency).await?;
    let family_before = sam.get("/api/profiles/alex/family").await?;
    let family_uses = bg.uses(emergency).await?;
    let pedigree_before = sam.get("/api/profiles/alex/pedigree").await?;
    assert_eq!(family_before.status, 200);
    assert_eq!(pedigree_before.status, 200);
    let nodes = pedigree_before.json["nodes"].as_array().expect("pedigree nodes");
    assert!(
        nodes
            .iter()
            .any(|n| n["id"] == json!(ordinary.id) && n["name"] == "Marl Fenreach")
    );
    let pedigree_uses = bg.uses(emergency).await?;
    {
        let mut conn = bg.env.pool().acquire().await?;
        ancestors::link_descendant(&mut conn, &sensitive, alex, "GGRMTH", true, sam_id, &src(alex)).await?;
    }
    let family_after = sam.get("/api/profiles/alex/family").await?;
    let family_after_uses = bg.uses(emergency).await?;
    let pedigree_after = sam.get("/api/profiles/alex/pedigree").await?;
    assert_eq!(family_after.status, 200);
    assert_eq!(pedigree_after.status, 200);
    assert_eq!(family_before.json, family_after.json);
    assert_eq!(pedigree_before.json, pedigree_after.json);
    assert_eq!(
        family_after_uses - pedigree_uses,
        family_uses - before,
        "a hidden shared relative was audited as read"
    );
    assert_eq!(
        bg.uses(emergency).await? - family_after_uses,
        pedigree_uses - family_uses
    );

    let own = bg.alex.get("/api/profiles/alex/pedigree").await?;
    let nodes = own.json["nodes"].as_array().expect("owner pedigree nodes");
    assert!(
        nodes
            .iter()
            .any(|n| n["name"] == "Ona Fenreach" && n["deceased"] == true)
    );
    assert!(nodes.iter().any(|n| n["id"] == json!(ordinary.id)));
    Ok(())
}

/// A shared relative's facts on an earlier day count as sensitive when its current revision is, as
/// the revision-access view rules. Sam's emergency read:sensitive alone does not bring them into
/// Alex's patterns for that day; Alex, with their own read:sensitive, still has them.
#[tokio::test]
async fn emergency_patterns_leave_out_a_shared_relative_that_is_sensitive_now() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::family::{FamilyCondition, MemberIn, ancestors, get};
    use ownhealth_rules::family::build_rendered;
    let mut bg = setup().await?;
    bg.grant_sam("viewer", &["read:records"]).await?;
    let mut sam = bg.sam().await?;
    let sam_id = bg.env.user("sam");
    let emergency = bg.open_for(sam_id, &mut sam, json!(["read:records"])).await?;
    // As in `hidden_shared_pedigree_links_do_not_use_emergency_scope`: inject a sensitive emergency
    // scope, which the normal setup refuses.
    sqlx::query("alter table break_glass_request drop constraint break_glass_request_categories_check")
        .execute(bg.env.pool())
        .await?;
    sqlx::query("update break_glass_request set categories = categories || array['read:sensitive'] where id = $1")
        .bind(emergency)
        .execute(bg.env.pool())
        .await?;
    let alex = bg.alex_id();
    let alex_user = bg.env.user("alex");
    let household = bg.env.fam().household_id;
    let mut conn = bg.env.pool().acquire().await?;
    let mut brother = MemberIn::new(alex, "BRO");
    brother.deceased = true;
    brother.conditions = vec![FamilyCondition {
        kind: "mi".into(),
        onset_age: Some(50),
        ..FamilyCondition::default()
    }];
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(None)
    });
    let link = ancestors::create(&mut conn, &brother, &src, "person", Some(alex_user)).await?;
    // The link dates from a month ago.
    sqlx::query("alter table family_member disable trigger family_member_lifecycle")
        .execute(&mut *conn)
        .await?;
    sqlx::query("update family_member set recorded_at = recorded_at - interval '30 days' where id = $1")
        .bind(link.id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("alter table family_member enable trigger family_member_lifecycle")
        .execute(&mut *conn)
        .await?;
    // Shared facts after the #305 cutover read by history version, so the patterns read today.
    let as_of = Utc::now().date_naive();
    let member = link.id.to_string();
    let pool = bg.env.pool().clone();
    // As the REST layer does for every request: Sam's open request counts only while armed.
    let reads = async |conn: &mut sqlx::PgConnection, user: Uuid| -> anyhow::Result<bool> {
        let (patterns, _) = ownhealth_core::break_glass::recording(async {
            ownhealth_core::break_glass::arm(user, pool.clone(), "synthetic patterns".into());
            let principal = Principal::session(user, household);
            let perm = effective_permission(&mut *conn, &principal, alex).await?;
            build_rendered(&mut *conn, &principal, &perm, as_of).await
        })
        .await;
        Ok(patterns?.to_string().contains(&member))
    };
    assert!(
        reads(&mut conn, sam_id).await?,
        "the relative counts while it is not sensitive"
    );

    let current = get(&mut conn, link.id).await?.expect("the shared relative");
    let mut sensitive = brother.clone();
    sensitive.sensitivity = vec!["mental_health".into()];
    ancestors::correct(&mut conn, &current, &sensitive, alex_user).await?;
    assert!(
        !reads(&mut conn, sam_id).await?,
        "a sensitive relative needs Sam's own read:sensitive"
    );
    assert!(reads(&mut conn, alex_user).await?);
    Ok(())
}

/// The facts of a shared relative and the sensitivity of its current revision are read together.
/// Here a correction that makes the relative sensitive commits after the patterns listed it as not
/// sensitive but before they read its facts (the second connection holds `src`, which only the
/// facts read needs, until the first is waiting on it). The facts read then sees the correction, so
/// Sam's emergency read:sensitive alone still does not count the relative. The patterns are read in
/// one read committed transaction, as a tool call reads them. A repeatable read (the pedigree page)
/// answers from the state it began with.
#[tokio::test]
async fn a_relative_made_sensitive_during_the_patterns_read_is_left_out() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::family::{FamilyCondition, MemberIn, ancestors, get};
    use ownhealth_rules::family::build_rendered;
    let mut bg = setup().await?;
    bg.grant_sam("viewer", &["read:records"]).await?;
    let mut sam = bg.sam().await?;
    let sam_id = bg.env.user("sam");
    let emergency = bg.open_for(sam_id, &mut sam, json!(["read:records"])).await?;
    sqlx::query("alter table break_glass_request drop constraint break_glass_request_categories_check")
        .execute(bg.env.pool())
        .await?;
    sqlx::query("update break_glass_request set categories = categories || array['read:sensitive'] where id = $1")
        .bind(emergency)
        .execute(bg.env.pool())
        .await?;
    let alex = bg.alex_id();
    let alex_user = bg.env.user("alex");
    let household = bg.env.fam().household_id;
    let mut conn = bg.env.pool().acquire().await?;
    let mut brother = MemberIn::new(alex, "BRO");
    brother.deceased = true;
    brother.conditions = vec![FamilyCondition {
        kind: "mi".into(),
        onset_age: Some(50),
        ..FamilyCondition::default()
    }];
    let src = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(None)
    });
    let link = ancestors::create(&mut conn, &brother, &src, "person", Some(alex_user)).await?;
    sqlx::query("alter table family_member disable trigger family_member_lifecycle")
        .execute(&mut *conn)
        .await?;
    sqlx::query("update family_member set recorded_at = recorded_at - interval '30 days' where id = $1")
        .bind(link.id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("alter table family_member enable trigger family_member_lifecycle")
        .execute(&mut *conn)
        .await?;
    // Shared facts after the #305 cutover read by history version, so the patterns read today.
    let as_of = Utc::now().date_naive();
    let member = link.id.to_string();
    let pool = bg.env.pool().clone();
    let reads = async |conn: &mut sqlx::PgConnection, user: Uuid| -> anyhow::Result<bool> {
        let (patterns, _) = ownhealth_core::break_glass::recording(async {
            ownhealth_core::break_glass::arm(user, pool.clone(), "synthetic patterns".into());
            let principal = Principal::session(user, household);
            let perm = effective_permission(&mut *conn, &principal, alex).await?;
            build_rendered(&mut *conn, &principal, &perm, as_of).await
        })
        .await;
        Ok(patterns?.to_string().contains(&member))
    };
    assert!(
        reads(&mut conn, sam_id).await?,
        "the relative counts while it is not sensitive"
    );

    let reader: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await?;
    let mut writer_conn = pool.acquire().await?;
    let mut writer = sqlx::Connection::begin(&mut *writer_conn).await?;
    let current = get(&mut writer, link.id).await?.expect("the shared relative");
    let mut sensitive = brother.clone();
    sensitive.sensitivity = vec!["mental_health".into()];
    ancestors::correct(&mut writer, &current, &sensitive, alex_user).await?;
    sqlx::query("lock table src in access exclusive mode")
        .execute(&mut *writer)
        .await?;
    let commit_when_waiting = async {
        loop {
            let waiting: Option<String> =
                sqlx::query_scalar("select query from pg_stat_activity where pid = $1 and wait_event_type = 'Lock'")
                    .bind(reader)
                    .fetch_optional(&pool)
                    .await?;
            if let Some(statement) = waiting {
                writer.commit().await?;
                return anyhow::Ok(statement);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let mut read = sqlx::Connection::begin(&mut *conn).await?;
    // The read must come to wait on `src`; a read that never does fails here instead of hanging.
    let (counted, committed) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(reads(&mut read, sam_id), commit_when_waiting)
    })
    .await?;
    let waited = committed?;
    assert!(
        waited.contains("from family_authored_change c left join src s"),
        "the correction came before the facts read: {waited}"
    );
    assert!(!counted?, "a sensitive relative needs Sam's own read:sensitive");
    Ok(())
}

/// A document list filtered by type reads only the scope that type needs, so it records no
/// emergency use of a scope only the other types need, whether it lists or searches page text. A
/// list that does show a document of an emergency scope records the use.
#[tokio::test]
async fn a_filtered_document_list_records_only_the_scope_it_used() -> R {
    let mut b = setup().await?;
    let lab = lab_document(&b).await?;
    // other bytes than the lab report's, or the upload would find that document again
    let mut others = Vec::new();
    for doc_type in ["genomics", "discharge"] {
        let id: Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, pages) \
             values ($1, $2, $3, 'application/pdf', 1, $4, 1) returning id",
        )
        .bind(b.env.fam().household_id)
        .bind(b.alex_id())
        .bind(format!("synthetic {doc_type} report").into_bytes())
        .bind(doc_type)
        .fetch_one(b.env.pool())
        .await?;
        others.push((doc_type, id));
    }
    for doc in std::iter::once(lab).chain(others.iter().map(|(_, id)| *id)) {
        sqlx::query(
            "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content, fts)
             values ($1, 1, 595, 842, true, 'Colesterol LDL 97 mg/dL', to_tsvector('simple', 'Colesterol LDL 97 mg/dL')) \
             on conflict (document_id, page_no) do update \
             set text_layer_ok = true, text_content = excluded.text_content, fts = excluded.fts",
        )
        .bind(doc)
        .execute(b.env.pool())
        .await?;
    }
    b.grant_sam("viewer", &["read:labs", "read:documents_text"]).await?;
    let mut sam = b.sam().await?;
    let id = b
        .open_for(b.env.user("sam"), &mut sam, json!(["read:genome", "read:records"]))
        .await?;
    let before = b.uses(id).await?;
    for query in ["?type=lab_report", "?type=lab_report&q=Colesterol"] {
        let r = sam.get(&format!("/api/profiles/alex/documents{query}")).await?;
        assert_eq!(r.status, 200, "{query}: {:?}", r.json);
        let ids: Vec<&str> = r.json["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["id"].as_str())
            .collect();
        assert_eq!(ids, [lab.to_string()], "{query}: {:?}", r.json);
        assert_eq!(b.uses(id).await?, before, "{query} recorded emergency use");
    }
    let mut uses = before;
    for (doc_type, doc) in others {
        let r = sam
            .get(&format!("/api/profiles/alex/documents?type={doc_type}"))
            .await?;
        assert_eq!(r.status, 200, "{:?}", r.json);
        assert_eq!(r.json["items"][0]["id"], json!(doc.to_string()), "{:?}", r.json);
        uses += 1;
        assert_eq!(b.uses(id).await?, uses, "{doc_type}");
    }
    Ok(())
}

/// A synthetic document of `doc_type` on Alex's profile, issued by `provider` on `day`.
async fn issued_document(b: &Bg, doc_type: &str, provider: &str, day: &str) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, \
         collected_at, pages) values ($1, $2, $3, 'application/pdf', 1, $4, $5, $6::date, 1) returning id",
    )
    .bind(b.env.fam().household_id)
    .bind(b.alex_id())
    .bind(format!("synthetic {doc_type} {provider} {day}").into_bytes())
    .bind(doc_type)
    .bind(provider)
    .bind(day)
    .fetch_one(b.env.pool())
    .await?)
}

/// A trend shows a source's label and lab only on the points it draws. A result it leaves out (one in
/// a minority unit) shows neither, so its genome report records no emergency use; a drawn one does.
#[tokio::test]
async fn a_trend_records_emergency_use_only_for_the_points_it_draws() -> R {
    let mut b = setup().await?;
    let report = issued_document(&b, "genomics", "GenLab", "2025-09-01").await?;
    let mut tx = b.env.pool().begin().await?;
    // (group, day, value, unit, cites the genome report)
    for (group, day, value, unit, cited) in [
        ("indice_bg", "2025-09-10", "64", "mg/dL", false),
        ("indice_bg", "2025-09-11", "66", "mg/dL", false),
        ("indice_bg", "2025-09-12", "3.5", "mmol/L", true),
        ("indice_bh", "2025-09-12", "3.5", "mmol/L", true),
    ] {
        let mut o = ObservationIn::from_json(json!({
            "profile_id": b.alex_id(),
            "category": "vital-signs",
            "printed_name": "Indice X",
            "printed_value": value,
            "printed_unit": unit,
            "value_num": value,
            "alias_group": group,
            "unit_ucum": unit,
            "derivation_version": "test",
            "effective_at": format!("{day}T08:00:00+00:00"),
            "sensitivity": [],
        }))?;
        let src = if cited {
            o.document_id = Some(report);
            let mut src = SrcIn::new("document_region");
            src.profile_id = Some(b.alex_id());
            src.document_id = Some(report);
            src.page_no = Some(1);
            src.bbox = Some([10.0, 20.0, 30.0, 40.0]);
            src.label = Some(format!("GenLab · {day} · p1"));
            src.actor_kind = "system".into();
            SrcRef::New(src)
        } else {
            SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))))
        };
        commit_observation(&mut tx, &o, &src, CommitOptions::new("person")).await?;
    }
    tx.commit().await?;
    b.grant_sam("viewer", &["read:vitals"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:genome"])).await?;
    let before = b.uses(id).await?;
    let r = sam.get("/api/profiles/alex/trend?code=indice_bg&window=all").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    let printed: Vec<&str> = r.json["points"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["printed"].as_str())
        .collect();
    assert_eq!(printed, ["64 mg/dL", "66 mg/dL"], "{:?}", r.json);
    assert!(!r.json.to_string().contains("GenLab"), "{:?}", r.json);
    assert_eq!(b.uses(id).await?, before, "a point left out recorded emergency use");
    // the control: a drawn point that cites the report shows its label, and records the use
    let r = sam.get("/api/profiles/alex/trend?code=indice_bh&window=all").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(
        r.json["points"][0]["src_label"],
        json!("GenLab · 2025-09-12 · p1"),
        "{:?}",
        r.json
    );
    assert_eq!(b.uses(id).await?, before + 1, "a drawn point recorded no emergency use");
    Ok(())
}

/// The timeline names a draw's lab (its report's issuer) only on the events it returns. A draw outside
/// the from/to window shows no provider, so a report opened through emergency access records no use;
/// the same draw inside the window does.
#[tokio::test]
async fn a_timeline_records_emergency_use_only_for_the_events_it_returns() -> R {
    let mut b = setup().await?;
    let letter = issued_document(&b, "discharge", "Hospital Norte", "2025-09-14").await?;
    let mut o = lab(b.alex_id(), "111", false)?;
    o.document_id = Some(letter);
    let mut tx = b.env.pool().begin().await?;
    let src = SrcRef::New(SrcIn::manual(Some(b.env.user("alex"))));
    commit_observation(&mut tx, &o, &src, CommitOptions::new("person")).await?;
    tx.commit().await?;
    b.grant_sam("viewer", &["read:labs"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let before = b.uses(id).await?;
    let r = sam.get("/api/profiles/alex/timeline?types=lab&from=2026-01-01").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["events"], json!([]), "{:?}", r.json);
    assert_eq!(b.uses(id).await?, before, "an event left out recorded emergency use");
    // the control: the draw inside the window names its lab, and records the use
    let r = sam.get("/api/profiles/alex/timeline?types=lab").await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert_eq!(r.json["events"][0]["provider"], json!("Hospital Norte"), "{:?}", r.json);
    assert_eq!(
        b.uses(id).await?,
        before + 1,
        "a returned event recorded no emergency use"
    );
    Ok(())
}

#[tokio::test]
async fn archive_intake_requires_records_on_the_guardians_own_grant() -> R {
    let mut b = setup().await?;
    b.grant_sam("guardian", &["read:summary", "read:sensitive"]).await?;
    let mut sam = b.sam().await?;
    let id = b.open_for(b.env.user("sam"), &mut sam, json!(["read:records"])).await?;
    let profile = me_alex(&mut sam).await?;
    assert_eq!(profile["break_glass"], true);
    assert_eq!(profile["archive_intake"], false);

    b.grant_sam("guardian", &["read:summary", "read:sensitive", "read:records"])
        .await?;
    assert_eq!(b.request(id).await?.0, "active");
    assert_eq!(me_alex(&mut sam).await?["archive_intake"], true);
    Ok(())
}

/// Issue 582: Settings says what the ZIP export leaves out, and the export reads with the person's own grant.
/// So `/me` tells that grant's scopes apart from those emergency access adds.
#[tokio::test]
async fn me_tells_the_own_scopes_apart_from_the_emergency_ones() -> R {
    let mut b = setup().await?;
    let own = ["read:genome_raw", "read:sensitive", "read:summary"];
    b.grant_sam("guardian", &own).await?;
    let mut sam = b.sam().await?;
    let before = me_alex(&mut sam).await?;
    assert_eq!(
        (&before["scopes"], &before["own_scopes"]),
        (&json!(own), &json!(own)),
        "no emergency access yet"
    );
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:genome"])).await?;
    let open = me_alex(&mut sam).await?;
    assert_eq!(open["break_glass"], true);
    assert_eq!(
        open["scopes"],
        json!(["read:genome", "read:genome_raw", "read:sensitive", "read:summary"])
    );
    assert_eq!(open["own_scopes"], json!(own));
    Ok(())
}

/// The get-route sweep reaches `/archive` with an ordinary lab PDF, which the route refuses for its
/// missing archive flag whatever the grant. A real archive PDF opens for a reviewer's own grant and
/// stays closed when only emergency access adds the scope its file needs: review never reads through
/// break-glass.
#[tokio::test]
async fn archive_review_opens_with_the_reviewers_own_grant_and_not_with_emergency_access() -> R {
    let mut b = setup().await?;
    let doc = lab_document(&b).await?;
    sqlx::query("update document set flags = flags || '{\"archive_source\":true}' where id = $1")
        .bind(doc)
        .execute(b.env.pool())
        .await?;
    let path = format!("/api/documents/{doc}/archive");
    b.grant_sam("guardian", &["read:summary", "read:labs"]).await?;
    let mut sam = b.sam().await?;
    let own = sam.get(&path).await?;
    assert_eq!(own.status, 200, "{:?}", own.json);
    assert_eq!(own.json["rows"], json!([]));

    b.grant_sam("guardian", &["read:summary"]).await?;
    b.open_for(b.env.user("sam"), &mut sam, json!(["read:labs"])).await?;
    let facts = sam.get(&format!("/api/documents/{doc}/facts")).await?;
    assert_eq!(facts.status, 200, "{:?}", facts.json);
    let emergency = sam.get(&path).await?;
    assert_eq!(emergency.status, 404, "{:?}", emergency.json);
    Ok(())
}
