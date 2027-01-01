//! Issue 640: the connection breaks at the last commit of a tool call or of a resource read. It is written down once, whether the
//! store carried the commit out or never got it: one audit row, one count. The answer goes by what is stored. While
//! nobody can know that, a call that writes tells whether the same call is safe to send again.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use common::*;
use ownhealth_core::Runtime;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Where the connection breaks, at the first commit after an audit row.
#[derive(Clone, Copy, PartialEq)]
enum Break {
    Never,
    /// The store never gets the commit.
    BeforeTheCommit,
    /// The same, and the id of the lost audit row goes to another call of the same token and tool.
    BeforeTheCommitIdTaken,
    /// The store commits and says so, and the server never hears it.
    AfterTheCommit,
    /// The same, but the commit reaches the store only when the server's next transaction already waits.
    LateCommit,
    /// As `AfterTheCommit`, and the token is deleted before the server comes back.
    AfterTheCommitTokenGone,
    /// As `AfterTheCommit`, and from then on nobody reaches the store.
    AfterTheCommitStoreAway,
    /// As `AfterTheCommit`, and from then on the store takes connections and says nothing on them after the login.
    AfterTheCommitStoreSilent,
    /// The store never gets the commit and does not notice that the server is gone: the call's transaction stays open
    /// until the test ends it.
    StaysOpen,
}

struct Link {
    at: Break,
    /// The way to the store that does not pass the relay.
    direct: PgPool,
    /// Only one connection breaks.
    taken: AtomicBool,
    /// The break is over, and all of it happened as asked.
    broken: watch::Sender<bool>,
    /// The test ends the transaction of `StaysOpen`.
    ended: watch::Sender<bool>,
    away: AtomicBool,
    silent: AtomicBool,
}

/// No step of a break lasts longer on a working store.
const LIMIT: Duration = Duration::from_secs(30);

fn holds(bytes: &[u8], text: &[u8]) -> bool {
    bytes.windows(text.len()).any(|w| w == text)
}

/// Whole messages of the protocol, however TCP cuts them.
struct Messages {
    from: OwnedReadHalf,
    read: Vec<u8>,
    /// Where the length stands: after the type byte, which the first message of a server does not have.
    length_at: usize,
}

impl Messages {
    fn new(from: OwnedReadHalf, length_at: usize) -> Messages {
        Messages {
            from,
            read: Vec::with_capacity(16384),
            length_at,
        }
    }

    /// The next message, or None at the end. A caller that stops waiting loses nothing.
    async fn next(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        loop {
            if let Some(length) = self.read.get(self.length_at..self.length_at + 4) {
                let end = self.length_at + usize::try_from(i32::from_be_bytes(length.try_into()?))?;
                if self.read.len() >= end {
                    self.length_at = 1;
                    return Ok(Some(self.read.drain(..end).collect()));
                }
            }
            if self.from.read_buf(&mut self.read).await? == 0 {
                return Ok(None);
            }
        }
    }
}

/// Return when a transaction in the store waits for the one of `backend`.
async fn until_one_waits(direct: &PgPool, backend: i32) -> anyhow::Result<()> {
    loop {
        let waits: bool = sqlx::query_scalar(
            "select exists (select from pg_stat_activity where datname = current_database() \
             and $1 = any (pg_blocking_pids(pid)))",
        )
        .bind(backend)
        .fetch_one(direct)
        .await?;
        if waits {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Return when no transaction in the store waits for another one.
async fn until_nobody_waits(direct: &PgPool) -> anyhow::Result<()> {
    loop {
        let waits: bool = sqlx::query_scalar(
            "select exists (select from pg_stat_activity where datname = current_database() \
             and cardinality(pg_blocking_pids(pid)) > 0)",
        )
        .fetch_one(direct)
        .await?;
        if !waits {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Pass everything on between the server and the store, up to the break. Every other connection works, unless the
/// store is away or silent. A connection from before the silence ends, and a later one gets no word after its login.
async fn relay(server: TcpStream, store: TcpStream, link: Arc<Link>) -> anyhow::Result<()> {
    server.set_nodelay(true)?;
    store.set_nodelay(true)?;
    let (from_server, mut to_server) = server.into_split();
    let (from_store, mut to_store) = store.into_split();
    let (mut asked, mut answered) = (Messages::new(from_server, 0), Messages::new(from_store, 1));
    let (mut audited, mut backend) = (false, 0);
    let (silent, mut logged_in) = (link.silent.load(Ordering::SeqCst), false);
    let commit = loop {
        tokio::select! {
            message = asked.next() => {
                let Some(message) = message? else {
                    return Ok(());
                };
                if link.away.load(Ordering::SeqCst) || (!silent && link.silent.load(Ordering::SeqCst)) {
                    return Ok(());
                }
                audited |= holds(&message, b"insert into audit_event");
                if link.at != Break::Never
                    && audited
                    && holds(&message, b"COMMIT\0")
                    && !link.taken.swap(true, Ordering::SeqCst)
                {
                    break message;
                }
                to_store.write_all(&message).await?;
            }
            message = answered.next() => {
                let Some(message) = message? else {
                    return Ok(());
                };
                // the store names its process once, right after the login
                if message[0] == b'K' {
                    backend = i32::from_be_bytes(message[5..9].try_into()?);
                }
                if silent && logged_in {
                    continue;
                }
                logged_in |= message[0] == b'Z';
                to_server.write_all(&message).await?;
            }
        }
    };
    let the_break = async {
        match link.at {
            Break::Never | Break::BeforeTheCommit => return Ok(()),
            Break::BeforeTheCommitIdTaken => {
                // what a store can do after a crash: the id of the lost row goes to another call. The store holds
                // the id for the lost call until that connection ends. The server hears nothing before both are over
                to_store.shutdown().await?;
                let taken = sqlx::query(
                    "insert into audit_event (id, ts, actor_kind, actor_id, token_id, via, action, tool, result_kind) \
                     overriding system value \
                     select pg_sequence_last_value(pg_get_serial_sequence('audit_event', 'id')::regclass), \
                     now() - interval '1 hour', actor_kind, actor_id, token_id, via, action, tool, result_kind \
                     from audit_event where via = 'mcp' order by id desc limit 1",
                )
                .execute(&link.direct)
                .await?;
                anyhow::ensure!(taken.rows_affected() == 1, "no call before this one");
                return Ok(());
            }
            Break::LateCommit => {
                to_server.shutdown().await?;
                until_one_waits(&link.direct, backend).await?;
            }
            Break::StaysOpen => {
                to_server.shutdown().await?;
                return until_one_waits(&link.direct, backend).await;
            }
            Break::AfterTheCommit
            | Break::AfterTheCommitTokenGone
            | Break::AfterTheCommitStoreAway
            | Break::AfterTheCommitStoreSilent => {}
        }
        to_store.write_all(&commit).await?;
        // read on until the store is ready for the next query: then the transaction is over
        let mut committed = false;
        loop {
            let message = answered.next().await?.context("the store hung up")?;
            // the store's own word that it committed, and did not roll back
            committed |= message[0] == b'C' && holds(&message, b"COMMIT\0");
            if message[0] == b'Z' {
                break;
            }
        }
        anyhow::ensure!(committed, "the store did not commit");
        if link.at == Break::AfterTheCommitTokenGone {
            sqlx::query("delete from api_token").execute(&link.direct).await?;
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(LIMIT, the_break).await??;
    link.away
        .store(link.at == Break::AfterTheCommitStoreAway, Ordering::SeqCst);
    link.silent
        .store(link.at == Break::AfterTheCommitStoreSilent, Ordering::SeqCst);
    link.broken.send_replace(true);
    if link.at == Break::StaysOpen {
        // both ways to the store stay open until then
        link.ended.subscribe().wait_for(|ended| *ended).await?;
    }
    Ok(())
}

/// Let the server of `w` reach the store through [`relay`].
async fn through_relay(w: &mut World, at: Break) -> anyhow::Result<Arc<Link>> {
    let direct: PgConnectOptions = w.db.url.parse()?;
    let store = (direct.get_host().to_string(), direct.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let through = direct.host("127.0.0.1").port(port).ssl_mode(PgSslMode::Disable);
    let link = Arc::new(Link {
        at,
        direct: w.db.pool.clone(),
        taken: AtomicBool::new(false),
        broken: watch::Sender::new(false),
        ended: watch::Sender::new(false),
        away: AtomicBool::new(false),
        silent: AtomicBool::new(false),
    });
    let seen = link.clone();
    tokio::spawn(async move {
        while let Ok((server, _)) = listener.accept().await {
            if seen.away.load(Ordering::SeqCst) {
                continue;
            }
            if let Ok(upstream) = TcpStream::connect(store.clone()).await {
                let link = seen.clone();
                tokio::spawn(async move {
                    if let Err(e) = relay(server, upstream, link).await {
                        eprintln!("the relay stopped: {e:#}");
                    }
                });
            }
        }
    });
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(through)
        .await?;
    w.rt = Runtime { pool, ..w.rt.clone() };
    Ok(link)
}

/// The result of every audit row of the only token, and its counted calls. The audit chain must hold.
async fn written(w: &World) -> anyhow::Result<(Vec<String>, i64)> {
    let mut c = w.conn().await?;
    let rows = sqlx::query_scalar("select coalesce(result_kind, '') from audit_event where via = 'mcp' order by id")
        .fetch_all(&mut *c)
        .await?;
    let calls = sqlx::query_scalar("select coalesce(sum(calls), 0)::bigint from mcp_usage")
        .fetch_one(&mut *c)
        .await?;
    let chain = ownhealth_core::audit::verify_chain(&mut c).await?;
    assert!(chain.ok(), "{chain:?}");
    Ok((rows, calls))
}

fn rows(kinds: &[&str]) -> Vec<String> {
    kinds.iter().map(|k| k.to_string()).collect()
}

const NOTE: &str = "Synthetic note for a lost commit";

fn search() -> (&'static str, Value) {
    ("search_observations", json!({"profile": "alex", "loinc": "13457-7"}))
}

/// The advice to a call that may be sent again as it is.
const SAFE: &str = "Send the same call again with the same token, profile and arguments";

fn proposal() -> (&'static str, Value) {
    (
        "propose",
        json!({"profile": "alex", "kind": "note", "payload": {"text": NOTE}}),
    )
}

/// One call, with an end also when the store hangs.
async fn ask(c: &Client, tool: &str, args: Value) -> anyhow::Result<ToolRes> {
    ask_within(LIMIT * 2, c, tool, args).await
}

async fn ask_within(limit: Duration, c: &Client, tool: &str, args: Value) -> anyhow::Result<ToolRes> {
    tokio::time::timeout(limit, c.call_tool(tool, args))
        .await
        .context("the call did not end")?
}

/// What the agent hears of `call` when its last commit breaks at `at`.
async fn broken_at(
    at: Break,
    (tool, args): (&str, Value),
) -> anyhow::Result<(World, Client, Arc<Link>, anyhow::Result<ToolRes>)> {
    broken_while(at, async |c, limit| ask_within(limit, c, tool, args).await).await
}

/// What the agent hears of `request` when its last commit breaks at `at`. One search, over a whole connection, is
/// written down before it.
async fn broken_while<T: std::fmt::Debug>(
    at: Break,
    request: impl AsyncFnOnce(&Client, Duration) -> anyhow::Result<T>,
) -> anyhow::Result<(World, Client, Arc<Link>, anyhow::Result<T>)> {
    let mut w = world().await?;
    let tok = w.tok().await?;
    let (first, plain) = search();
    w.connect_real(&tok).await?.call_tool(first, plain).await?.ok();
    assert_eq!(written(&w).await?, (rows(&["ok"]), 1));
    let link = through_relay(&mut w, at).await?;
    let c = w.connect_real(&tok).await?;
    // the test looks at the store before it looks at an error
    let limit = if at == Break::AfterTheCommitStoreSilent {
        LIMIT
    } else {
        LIMIT * 2
    };
    let answer = request(&c, limit).await;
    if at == Break::Never {
        assert!(
            !link.taken.load(Ordering::SeqCst),
            "a break nobody asked for: {answer:?}"
        );
    } else {
        let mut broken = link.broken.subscribe();
        let told = tokio::time::timeout(LIMIT, broken.wait_for(|b| *b)).await.is_ok();
        assert!(told, "the connection did not break as asked: {answer:?}");
    }
    Ok((w, c, link, answer))
}

/// How many proposals wait for a person.
async fn proposals(w: &World) -> anyhow::Result<i64> {
    let sql = "select count(*) from review_item where kind = 'agent_proposal'";
    Ok(sqlx::query_scalar(sql).fetch_one(&w.db.pool).await?)
}

#[tokio::test]
async fn a_call_whose_commit_arrived_unheard_is_written_down_once() -> R {
    let (w, c, _, answer) = broken_at(Break::AfterTheCommit, search()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok"]), 2),
        "one row and one count: {answer:?}"
    );
    let told = answer?.ok();
    // the next call works, and gives what the broken one gave
    let (tool, args) = search();
    let next = ask(&c, tool, args).await?.ok();
    assert_eq!(told["data"], next["data"]);
    assert_eq!(written(&w).await?, (rows(&["ok", "ok", "ok"]), 3));
    Ok(())
}

#[tokio::test]
async fn a_call_whose_commit_never_arrived_is_written_down_once() -> R {
    let (w, .., answer) = broken_at(Break::BeforeTheCommit, search()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "error"]), 2),
        "one row and one count: {answer:?}"
    );
    assert_eq!(answer?.err()["code"], "internal_error");
    Ok(())
}

/// A read that stores no state, so that its last transaction holds the count and the audit row only.
const CALCULATORS: &str = "ownhealth://profile/alex/calculators";

/// The same for a resource read: what the agent hears when its last commit breaks at `at`.
async fn read_broken_at(at: Break) -> anyhow::Result<(World, Client, anyhow::Result<Value>)> {
    let (w, c, _, answer) = broken_while(at, async |c, limit| {
        let read = tokio::time::timeout(limit, c.read_resource(CALCULATORS));
        read.await
            .context("the read did not end")?
            .map_err(|e| anyhow::anyhow!("{e}"))
    })
    .await?;
    Ok((w, c, answer))
}

#[tokio::test]
async fn a_read_whose_commit_arrived_unheard_is_written_down_once() -> R {
    let (w, c, answer) = read_broken_at(Break::AfterTheCommit).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok"]), 2),
        "one row and one count: {answer:?}"
    );
    // the agent gets what the next read gives
    let next = c.read_text(CALCULATORS).await?;
    assert_eq!(answer?["contents"][0]["text"], json!(next));
    Ok(())
}

#[tokio::test]
async fn a_read_whose_commit_never_arrived_is_written_down_once() -> R {
    let (w, _, answer) = read_broken_at(Break::BeforeTheCommit).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "error"]), 2),
        "one row and one count: {answer:?}"
    );
    let told = format!("{:?}", answer.err());
    assert!(told.contains("Internal error"), "{told}");
    Ok(())
}

/// After a crash the store can give the id of the lost row to another call. That row does not speak for this call.
#[tokio::test]
async fn a_lost_call_is_not_taken_for_the_call_that_got_its_id() -> R {
    let (w, .., answer) = broken_at(Break::BeforeTheCommitIdTaken, search()).await?;
    // the first search, the call that got the id, and the lost call
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok", "error"]), 2),
        "the lost call is written down: {answer:?}"
    );
    assert_eq!(answer?.err()["code"], "internal_error");
    Ok(())
}

/// The relay itself changes nothing.
#[tokio::test]
async fn a_call_over_a_whole_connection_is_written_down_once() -> R {
    let (w, .., answer) = broken_at(Break::Never, search()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok"]), 2),
        "one row and one count: {answer:?}"
    );
    answer?.ok();
    Ok(())
}

/// The call's own transaction is still open when the server comes back: the server waits for its end before it asks.
#[tokio::test]
async fn a_call_whose_commit_comes_in_late_is_written_down_once() -> R {
    let (w, .., answer) = broken_at(Break::LateCommit, search()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok"]), 2),
        "one row and one count: {answer:?}"
    );
    answer?.ok();
    Ok(())
}

/// The data left while the token was good, so the call stays as it was written down.
#[tokio::test]
async fn a_call_whose_token_is_deleted_after_its_commit_is_written_down_once() -> R {
    let (w, .., answer) = broken_at(Break::AfterTheCommitTokenGone, search()).await?;
    // the counts went with the token
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 0), "one row: {answer:?}");
    answer?.ok();
    Ok(())
}

#[tokio::test]
async fn a_proposal_whose_commit_arrived_unheard_is_answered_as_saved() -> R {
    let (w, .., answer) = broken_at(Break::AfterTheCommit, proposal()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "ok"]), 2),
        "one row and one count: {answer:?}"
    );
    assert_eq!(answer?.ok()["data"]["status"], "queued_for_review");
    assert_eq!(proposals(&w).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_proposal_whose_commit_never_arrived_may_be_sent_again() -> R {
    let (w, c, _, answer) = broken_at(Break::BeforeTheCommit, proposal()).await?;
    assert_eq!(
        written(&w).await?,
        (rows(&["ok", "error"]), 2),
        "one row and one count: {answer:?}"
    );
    let told = answer?.err();
    assert_eq!(told["code"], "internal_error", "{told}");
    assert_eq!(proposals(&w).await?, 0, "nothing was saved");
    let (tool, args) = proposal();
    ask(&c, tool, args).await?.ok();
    assert_eq!(proposals(&w).await?, 1);
    Ok(())
}

/// Nobody can be asked: a call that writes says so, and does not ask for a repeat.
#[tokio::test]
async fn a_proposal_with_the_store_away_has_an_unknown_outcome() -> R {
    let (w, .., answer) = broken_at(Break::AfterTheCommitStoreAway, proposal()).await?;
    assert!(
        matches!(&answer, Ok(a) if a.is_error && a.sc["code"] == "outcome_unknown"),
        "the agent was told: {answer:?}"
    );
    let told = answer?;
    let fix = told.sc["fix"].as_str().unwrap_or_default();
    assert!(fix.starts_with("Ask the person to check Import & review"), "{fix}");
    assert!(!told.raw.to_string().contains(NOTE), "{}", told.raw);
    assert!(!told.raw.to_string().contains("alex"), "{}", told.raw);
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 2));
    assert_eq!(proposals(&w).await?, 1);
    Ok(())
}

/// The store takes the new connection and never answers on it: the call ends all the same, and the connection it gave
/// up does not keep its place in the pool.
#[tokio::test]
async fn a_proposal_with_a_silent_store_has_an_unknown_outcome() -> R {
    let (w, .., answer) = broken_at(Break::AfterTheCommitStoreSilent, proposal()).await?;
    assert!(
        matches!(&answer, Ok(a) if a.is_error && a.sc["code"] == "outcome_unknown"),
        "the agent was told: {answer:?}"
    );
    let free = async {
        while w.rt.pool.size() as usize > w.rt.pool.num_idle() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let freed = tokio::time::timeout(LIMIT, free).await.is_ok();
    assert!(freed, "a connection that says nothing keeps its place");
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 2));
    assert_eq!(proposals(&w).await?, 1);
    Ok(())
}

/// With a `request_id` the same call may be sent again, and it is saved once.
#[tokio::test]
async fn a_proposal_with_a_request_id_may_be_sent_again_after_an_unknown_outcome() -> R {
    let (tool, mut args) = proposal();
    args["request_id"] = json!("3f2c9a4e-8b1d-4c7a-9e2f-5a6b7c8d9e0f");
    let (w, c, link, answer) = broken_at(Break::AfterTheCommitStoreAway, (tool, args.clone())).await?;
    assert!(
        matches!(&answer, Ok(a) if a.is_error && a.sc["code"] == "outcome_unknown"
            && a.sc["fix"].as_str().is_some_and(|fix| fix.starts_with(SAFE))),
        "the agent was told: {answer:?}"
    );
    link.away.store(false, Ordering::SeqCst);
    let again = ask(&c, tool, args).await?.ok();
    assert_eq!(again["data"]["replayed"], true, "{again}");
    assert_eq!(proposals(&w).await?, 1);
    Ok(())
}

/// Without a profile, and with `me`, the token decides whose call it is, and that can be another person by the next
/// call. So a `request_id` alone does not make the call safe to send again.
#[tokio::test]
async fn a_proposal_that_names_no_profile_is_not_safe_to_send_again() -> R {
    for profile in [None, Some("me")] {
        let (tool, mut args) = proposal();
        args["request_id"] = json!("3f2c9a4e-8b1d-4c7a-9e2f-5a6b7c8d9e0f");
        let named = args.as_object_mut().context("an object")?;
        named.shift_remove("profile");
        named.extend(profile.map(|p| ("profile".to_string(), json!(p))));
        let (w, .., answer) = broken_at(Break::AfterTheCommitStoreAway, (tool, args)).await?;
        assert!(
            matches!(&answer, Ok(a) if a.is_error && a.sc["code"] == "outcome_unknown"
                && a.sc["fix"].as_str().is_some_and(|fix| fix.starts_with("Ask the person"))),
            "{profile:?}, the agent was told: {answer:?}"
        );
        assert_eq!(proposals(&w).await?, 1, "{profile:?}");
    }
    Ok(())
}

/// The wait for a transaction that stays open ends in the store too, and not only in the server.
async fn the_wait_ends_in_the_store(w: &World) {
    let ended = tokio::time::timeout(LIMIT, until_nobody_waits(&w.db.pool)).await;
    assert!(matches!(ended, Ok(Ok(()))), "somebody still waits: {ended:?}");
}

/// The call's own transaction never ends: the wait for it does, and nothing is known of the call.
#[tokio::test]
async fn a_proposal_whose_transaction_stays_open_has_an_unknown_outcome() -> R {
    let (w, c, link, answer) = broken_at(Break::StaysOpen, proposal()).await?;
    assert!(
        matches!(&answer, Ok(a) if a.is_error && a.sc["code"] == "outcome_unknown"),
        "the agent was told: {answer:?}"
    );
    the_wait_ends_in_the_store(&w).await;
    link.ended.send_replace(true);
    // the next call waits until the store has undone the lost one
    let (tool, args) = proposal();
    ask(&c, tool, args).await?.ok();
    assert_eq!(proposals(&w).await?, 1);
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 2));
    Ok(())
}

/// A call that only reads ends too, and fails as any call does.
#[tokio::test]
async fn a_search_whose_transaction_stays_open_ends() -> R {
    let (w, c, link, answer) = broken_at(Break::StaysOpen, search()).await?;
    assert!(
        matches!(&answer, Err(e) if e.to_string().contains("Internal error")),
        "the agent was told: {answer:?}"
    );
    the_wait_ends_in_the_store(&w).await;
    link.ended.send_replace(true);
    let (tool, args) = search();
    ask(&c, tool, args).await?.ok();
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 2));
    Ok(())
}

/// A call that only reads has no such outcome: it fails as any call does while the store is away.
#[tokio::test]
async fn a_search_with_the_store_away_fails_as_before() -> R {
    let (w, .., answer) = broken_at(Break::AfterTheCommitStoreAway, search()).await?;
    assert!(
        matches!(&answer, Err(e) if e.to_string().contains("Internal error")),
        "the agent was told: {answer:?}"
    );
    assert_eq!(written(&w).await?, (rows(&["ok", "ok"]), 2));
    Ok(())
}
