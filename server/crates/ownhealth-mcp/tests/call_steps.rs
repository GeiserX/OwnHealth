//! Issue 610: the calls that read one state of the store run in three transactions. The first decides the moment
//! of the read, the second reads, the third checks the budget and writes the audit row. These tests stop a call
//! between two of them: a lock on the samples holds it before the second, a lock on the token's count of the day
//! before the third.

mod common;

use std::time::Duration;

use chrono::{DateTime, Utc};
use common::*;
use ownhealth_core::access::{Principal, lock_own_permission, revoke_grant, set_grant};
use ownhealth_core::derived_wearables as dw;
use ownhealth_mcp::limits;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use uuid::Uuid;

const BEFORE_THE_READ: &str = "lock table wearable_sample in access exclusive mode";
const BEFORE_THE_AUDIT_ROW: &str = "select 1 from mcp_usage for update";

/// A transaction that holds what `sql` locks, and its backend.
async fn hold(w: &World, sql: &'static str) -> anyhow::Result<(Transaction<'static, Postgres>, i32)> {
    // the row of tomorrow too, for a call that comes after midnight
    w.exec(
        "insert into mcp_usage (token_id, day, calls, facts, bytes, lookups, proposals) \
         select distinct token_id, day + 1, 0, 0, 0, 0, 0 from mcp_usage on conflict do nothing",
    )
    .await?;
    let mut tx = w.db.pool.begin().await?;
    sqlx::query(sql).execute(&mut *tx).await?;
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    Ok((tx, pid))
}

/// The results of the token's audit rows, oldest first.
async fn audited(w: &World, tok: &str) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select coalesce(result_kind, '') from audit_event where token_id = $1 and via = 'mcp' order by id",
    )
    .bind(w.token_id(tok).await?)
    .fetch_all(&w.db.pool)
    .await?)
}

/// `(calls, facts, bytes)` of the token, over its days: a test can pass midnight.
async fn counted(w: &World, tok: &str) -> anyhow::Result<(i64, i64, i64)> {
    Ok(
        sqlx::query_as("select sum(calls), sum(facts), sum(bytes)::bigint from mcp_usage where token_id = $1")
            .bind(w.token_id(tok).await?)
            .fetch_one(&w.db.pool)
            .await?,
    )
}

fn ldl(profile: &str) -> Value {
    json!({"profile": profile, "loinc": "13457-7", "detail": "full"})
}

const STATUS: &str = "ownhealth://profile/alex/status";
/// A read that stores no state: two reads of the status already take turns to store theirs.
const CALCULATORS: &str = "ownhealth://profile/alex/calculators";

/// Everything the answer to one request holds: a tool call, or a read when `args` is None.
async fn ask(c: &Client, args: Option<&Value>) -> anyhow::Result<Value> {
    let http = match args {
        Some(args) => {
            c.raw("tools/call", json!({"name": "search_observations", "arguments": args}))
                .await?
        }
        None => c.raw("resources/read", json!({"uri": CALCULATORS})).await?,
    };
    Ok(http.json())
}

fn refused(answer: &Value) -> bool {
    answer.get("error").is_some() || answer["result"]["isError"] == json!(true)
}

/// Let go of `tx` when two requests wait.
async fn release_when_two_wait(w: &World, tx: Transaction<'static, Postgres>) -> R {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() \
             and cardinality(pg_blocking_pids(pid)) > 0",
        )
        .fetch_one(&w.db.pool)
        .await?;
        if waiting == 2 {
            break;
        }
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "{waiting} requests wait");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tx.rollback().await?;
    Ok(())
}

/// A day's budget with room for one more answer, and two requests that both have theirs ready. False when
/// the day of the limits changed in between: then each request can be counted on a day of its own.
async fn only_one_takes_the_rest(args: Option<&Value>) -> anyhow::Result<bool> {
    let w = world().await?;
    let day = limits::today(&mut *w.conn().await?).await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    let first = ask(&c, args).await?;
    assert!(!refused(&first), "{first}");
    let (calls, facts, bytes) = counted(&w, &tok).await?;
    assert_eq!(calls, 1);
    w.set_limit(&tok, "egress_bytes_per_day", bytes * 5 / 2).await?;

    let (tx, _) = hold(&w, BEFORE_THE_AUDIT_ROW).await?;
    let (one, two, released) = tokio::join!(ask(&c, args), ask(&c, args), release_when_two_wait(&w, tx));
    released?;
    let (one, two) = (one?, two?);
    if limits::today(&mut *w.conn().await?).await? != day {
        return Ok(false);
    }
    let (answer, refusal) = if refused(&one) { (two, one) } else { (one, two) };
    assert!(!refused(&answer), "both were refused: {answer}");
    assert!(refused(&refusal), "both answers went out over the budget");
    let text = refusal.to_string();
    assert!(text.contains("budget"), "{text}");
    for data in ["\"results\"", "contents", "Colesterol", "state_hash"] {
        assert!(!text.contains(data), "a refused request returned data: {text}");
    }
    let (calls, facts_now, bytes_now) = counted(&w, &tok).await?;
    assert_eq!(
        (calls, facts_now),
        (3, facts * 2),
        "each call counts, only one with its facts"
    );
    assert!(bytes_now <= bytes * 5 / 2, "{bytes_now} bytes of {bytes} * 2.5");
    let mut kinds = audited(&w, &tok).await?;
    kinds.sort();
    assert_eq!(kinds, ["denied", "ok", "ok"]);
    Ok(true)
}

async fn assert_only_one_takes_the_rest(args: Option<Value>) -> R {
    while !only_one_takes_the_rest(args.as_ref()).await? {}
    Ok(())
}

#[tokio::test]
async fn two_calls_at_once_cannot_both_take_the_rest_of_the_budget() -> R {
    assert_only_one_takes_the_rest(Some(ldl("alex"))).await
}

#[tokio::test]
async fn two_reads_at_once_cannot_both_take_the_rest_of_the_budget() -> R {
    assert_only_one_takes_the_rest(None).await
}

/// Alex may see Sam's results; `change` runs when a call about them has been let in and has not read yet.
async fn sam_while(narrowed: Option<&[&str]>) -> anyhow::Result<(World, String, ToolRes, ToolRes)> {
    let w = world().await?;
    let (alex, sam) = (w.user("alex"), w.pid("sam"));
    let labs = scopes(&["read:summary", "read:labs", "read:vitals"]);
    let mut c = w.conn().await?;
    set_grant(&mut c, alex, sam, "viewer", Some(&labs), None, None).await?;
    drop(c);
    let tok = w
        .token(Tok {
            profiles: vec!["sam"],
            ..Tok::default()
        })
        .await?;
    let cl = w.connect_real(&tok).await?;
    let before = cl.call("search_observations", ldl("sam")).await?;
    let (mut tx, pid) = hold(&w, BEFORE_THE_READ).await?;
    let mut call = std::pin::pin!(cl.call_tool("search_observations", ldl("sam")));
    until_it_waits(&w, pid, call.as_mut(), "the call").await?;
    match narrowed {
        Some(left) => set_grant(&mut tx, alex, sam, "viewer", Some(&scopes(left)), None, None).await?,
        None => assert!(revoke_grant(&mut tx, alex, sam).await?),
    }
    tx.commit().await?;
    let answer = call.await?;
    Ok((w, tok, before, answer))
}

#[tokio::test]
async fn access_withdrawn_before_the_read_refuses_the_call() -> R {
    let (w, tok, before, answer) = sam_while(None).await?;
    assert_eq!(before.ok()["data"]["results"].as_array().map(Vec::len), Some(1));
    let e = answer.err();
    assert!(e.get("data").is_none(), "{e}");
    assert_eq!(audited(&w, &tok).await?, ["ok", "denied"]);
    let (calls, facts, _) = counted(&w, &tok).await?;
    assert_eq!((calls, facts), (2, 1));
    // the same refusal as for a call that starts after the withdrawal
    let c = w.connect_real(&tok).await?;
    assert_eq!(e, c.call_tool("search_observations", ldl("sam")).await?.err());
    Ok(())
}

#[tokio::test]
async fn access_narrowed_before_the_read_counts_for_the_answer_and_its_audit_row() -> R {
    let (w, tok, before, answer) = sam_while(Some(&["read:summary", "read:vitals"])).await?;
    assert_eq!(before.ok()["data"]["results"].as_array().map(Vec::len), Some(1));
    let answer = answer.ok();
    assert_eq!(facts(&answer["data"]), Vec::<Value>::new(), "{answer}");
    let rows: Vec<(String, i32, Option<Vec<String>>)> = sqlx::query_as(
        "select result_kind, rows_out, src_ids from audit_event where token_id = $1 and via = 'mcp' order by id",
    )
    .bind(w.token_id(&tok).await?)
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].2.as_deref(), Some(&[w.s("sam_ldl")][..]), "{rows:?}");
    assert_eq!(rows[1], ("ok".to_string(), 0, None), "{rows:?}");
    Ok(())
}

const NAME: &str = "Xilonen";

/// The answer to a pseudonymous request for `uri`, or else for `tool`. While it waits for `lock`, Alex's name changes to
/// the second of `names` (from the first, if there is one) and a note and a condition with `text` arrive.
async fn answer_while_renamed(
    names: (Option<&str>, &str),
    text: &str,
    tool: &str,
    args: Value,
    uri: Option<&str>,
    lock: &'static str,
) -> anyhow::Result<String> {
    let w = world().await?;
    let alex = w.pid("alex");
    let rename = "update profile set display_name = $1 where id = $2";
    if let Some(first) = names.0 {
        sqlx::query(rename).bind(first).bind(alex).execute(&w.db.pool).await?;
    }
    let tok = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let c = w.connect_real(&tok).await?;
    let (mut tx, pid) = hold(&w, lock).await?;
    let mut call = std::pin::pin!(async {
        match uri {
            Some(uri) => c.read_text(uri).await,
            None => Ok(c.call(tool, args).await?.ok().to_string()),
        }
    });
    until_it_waits(&w, pid, call.as_mut(), "the request").await?;
    sqlx::query(rename).bind(names.1).bind(alex).execute(&mut *tx).await?;
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, lang, attach_to, body, effective_at, src_id) \
         values ($1, 'priorities', 'person', 'en', 'status', $2, now(), $3)",
    )
    .bind(alex)
    .bind(text)
    .bind(w.s("note"))
    .execute(&mut *tx)
    .await?;
    add_record_json(&mut tx, "condition", json!({"profile_id": alex, "text": text}), alex).await?;
    tx.commit().await?;
    call.await
}

/// [`NAME`] is in the text: the new name when it is `given`, else the one that Alex had until then. The answer has the
/// text and not the name.
async fn assert_name_is_replaced(given: bool, tool: &str, args: Value, uri: Option<&str>, lock: &'static str) -> R {
    let named = format!("{NAME} Prueba");
    let names = if given {
        (None, named.as_str())
    } else {
        (Some(named.as_str()), "Itzayana Prueba")
    };
    let text = format!("Synthetic words about {NAME}");
    let answer = answer_while_renamed(names, &text, tool, args, uri, lock).await?;
    assert!(!answer.contains(NAME), "the name went out, given: {given}: {answer}");
    assert!(answer.contains("Synthetic words about [name]"), "{answer}");
    Ok(())
}

#[tokio::test]
async fn a_name_given_before_the_read_is_replaced_in_the_status() -> R {
    assert_name_is_replaced(
        true,
        "get_health_status",
        json!({"profile": "alex"}),
        None,
        BEFORE_THE_READ,
    )
    .await
}

#[tokio::test]
async fn a_name_given_before_the_read_is_replaced_in_the_status_resource() -> R {
    assert_name_is_replaced(true, "", Value::Null, Some(STATUS), BEFORE_THE_READ).await
}

const BEFORE_THE_CONDITIONS: &str = "lock table condition in access exclusive mode";

/// A call in one transaction sees what others commit while it runs.
#[tokio::test]
async fn a_name_given_during_a_call_in_one_transaction_is_replaced() -> R {
    let args = json!({"profile": "alex", "kind": "condition"});
    assert_name_is_replaced(true, "list_records", args, None, BEFORE_THE_CONDITIONS).await
}

#[tokio::test]
async fn a_name_taken_away_before_the_read_is_replaced_in_the_status() -> R {
    assert_name_is_replaced(
        false,
        "get_health_status",
        json!({"profile": "alex"}),
        None,
        BEFORE_THE_READ,
    )
    .await
}

#[tokio::test]
async fn a_name_taken_away_before_the_read_is_replaced_in_the_status_resource() -> R {
    assert_name_is_replaced(false, "", Value::Null, Some(STATUS), BEFORE_THE_READ).await
}

#[tokio::test]
async fn a_name_taken_away_during_a_call_in_one_transaction_is_replaced() -> R {
    let args = json!({"profile": "alex", "kind": "condition"});
    assert_name_is_replaced(false, "list_records", args, None, BEFORE_THE_CONDITIONS).await
}

/// The old name and the new one share a word, and the text has them in each other.
#[tokio::test]
async fn a_name_that_shares_a_word_with_the_new_one_is_replaced_whole() -> R {
    let names = (Some("Anne-Marie"), "Marie Williams");
    let (text, args) = ("Synthetic words about Anne-Marie Williams", json!({"profile": "alex"}));
    let answer = answer_while_renamed(names, text, "get_health_status", args, None, BEFORE_THE_READ).await?;
    let whole = answer.contains("words about [name]") && !answer.contains("Anne-") && !answer.contains("Williams");
    assert!(whole, "a part of the name went out: {answer}");
    Ok(())
}

/// Two households can each have a `sam`. A token in minimal mode reads the handle of the one it asked for, also when
/// the grant of that one ends during the read: a grant ends by the clock, which goes on in a snapshot, and the read was
/// let in. False when the grant ended before the access check, as it can on a slow machine, and the read was refused. On
/// the `last` try that is an error. Every other failure of the wait is one on each try.
async fn each_sam_keeps_its_own_handle(last: bool) -> anyhow::Result<bool> {
    const OTHER: &str = "the other sam";
    let mut w = world().await?;
    let alex = w.user("alex");
    let other: Uuid = sqlx::query_scalar(
        "with h as (insert into household (name) values ('Prueba') returning id) \
         insert into profile (household_id, slug, display_name) select id, 'sam', 'Sam Prueba' from h returning id",
    )
    .fetch_one(&w.db.pool)
    .await?;
    w.family.profiles.insert(OTHER.into(), other);
    let labs = scopes(&["read:summary", "read:labs"]);
    let mut c = w.conn().await?;
    for id in [w.pid("sam"), other] {
        set_grant(&mut c, alex, id, "viewer", Some(&labs), None, None).await?;
    }
    let tok = w
        .token(Tok {
            profiles: vec!["sam", OTHER],
            identity_mode: "minimal",
            ..Tok::default()
        })
        .await?;
    let cl = w.connect_real(&tok).await?;
    for asked in ["sam", OTHER] {
        let handle = w.handle(&tok, asked).await?;
        let uri = format!("ownhealth://profile/{handle}/calculators");
        let answer: Value = serde_json::from_str(&cl.read_text(&uri).await?)?;
        assert_eq!(answer["profile"], json!(handle), "{asked}: {answer}");
    }

    let handle = w.handle(&tok, "sam").await?;
    let uri = format!("ownhealth://profile/{handle}/calculators");
    // the values are read after the access check
    let (tx, pid) = hold(&w, "lock table observation in access exclusive mode").await?;
    // by the clock of the database, which ends it, and long enough for the read to come to the lock
    let ends: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp() + interval '10 seconds'")
        .fetch_one(&mut *c)
        .await?;
    set_grant(&mut c, alex, w.pid("sam"), "viewer", Some(&labs), None, Some(ends)).await?;
    let mut read = std::pin::pin!(cl.read_text(&uri));
    let ended = "select clock_timestamp() >= $1";
    if let Err(never) = until_it_waits(&w, pid, read.as_mut(), "the read").await {
        let said = never.to_string();
        let refused = said.starts_with("the read was answered before it waited: Err(")
            && said.contains("Resource not available to this token (profile_not_granted).");
        if refused && !last && sqlx::query_scalar(ended).bind(ends).fetch_one(&mut *c).await? {
            return Ok(false);
        }
        return Err(never);
    }
    while !sqlx::query_scalar::<_, bool>(ended)
        .bind(ends)
        .fetch_one(&mut *c)
        .await?
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tx.rollback().await?;
    let answer: Value = serde_json::from_str(&read.await?)?;
    assert_eq!(answer["profile"], json!(handle), "the grant ended: {answer}");
    Ok(true)
}

#[tokio::test]
async fn a_read_keeps_the_handle_of_its_person_beside_another_with_the_same_slug() -> R {
    for last in [false, false, true] {
        if each_sam_keeps_its_own_handle(last).await? {
            break;
        }
    }
    Ok(())
}

/// Phone counts of two days, as a CSV of daily values.
fn csv(source: &str) -> String {
    let mut out = String::from(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,\
         boundary,coverage,sample_count,sensitive\n",
    );
    for (day, value) in [("2026-03-28", 500), ("2026-03-29", 560)] {
        out.push_str(&format!(
            "{day},steps,sum,{value},count,{source},apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,false\n"
        ));
    }
    out
}

/// File `source`'s series on Alex's profile in `tx`, under the id `id`.
async fn file_series(tx: &mut PgConnection, w: &World, source: &str, id: &str) -> R {
    let principal = Principal::session(w.user("alex"), w.family.household_id);
    let perm = lock_own_permission(&mut *tx, &principal, w.pid("alex")).await?;
    let csv = csv(source);
    let preview = dw::parse(csv.as_bytes())?;
    let saved = dw::save(&mut *tx, &perm, &format!("{source}.csv"), csv.as_bytes(), &preview).await?;
    assert_eq!(saved.to_string(), id, "the series took the id the test chose");
    Ok(())
}

async fn next_series_id(w: &World, id: &str) -> R {
    w.exec(&format!(
        "alter table wearable_derivation alter column id set default '{id}'::uuid"
    ))
    .await
}

const A: &str = "00000000-0000-4000-8000-000000000001";
const B: &str = "80000000-0000-4000-8000-000000000000";
const C: &str = "ffffffff-ffff-4fff-bfff-ffffffffffff";

/// When a write that starts between the first two steps of the first page ends.
#[derive(Clone, Copy, PartialEq)]
enum Ends {
    BeforeTheRead,
    AfterThePage,
}

/// The first page of `args`, stopped between its first two steps while `write` runs, and the page after it.
async fn two_pages(
    w: &World,
    args: Value,
    ends: Ends,
    write: impl AsyncFnOnce(&mut PgConnection) -> R,
) -> anyhow::Result<(Value, Value)> {
    let cl = w.connect(&w.tok().await?).await?;
    let (holder, pid) = hold(w, BEFORE_THE_READ).await?;
    let mut call = std::pin::pin!(cl.call("get_wearables", args.clone()));
    until_it_waits(w, pid, call.as_mut(), "the first page").await?;
    let mut writer = w.db.pool.begin().await?;
    write(&mut *writer).await?;
    let mut writer = Some(writer);
    if ends == Ends::BeforeTheRead
        && let Some(tx) = writer.take()
    {
        tx.commit().await?;
    }
    holder.rollback().await?;
    // it does not wait for a write that began after its moment
    let first = tokio::time::timeout(Duration::from_secs(20), call).await??.ok();
    if let Some(tx) = writer.take() {
        tx.commit().await?;
    }
    let mut next = args;
    next["cursor"] = first["next_cursor"].clone();
    assert!(next["cursor"].is_string(), "{first}");
    let second = cl.call("get_wearables", next).await?.ok();
    Ok((first, second))
}

async fn assert_no_page_lists_a_later_series(ends: Ends) -> R {
    let w = world().await?;
    for (source, id) in [("Phone A", A), ("Phone C", C)] {
        next_series_id(&w, id).await?;
        let mut tx = w.db.pool.begin().await?;
        file_series(&mut tx, &w, source, id).await?;
        tx.commit().await?;
    }
    next_series_id(&w, B).await?;
    let args = json!({"profile": "alex", "view": "derived", "from": "2026-03-28", "to": "2026-03-29", "limit": 1});
    let (first, second) = two_pages(&w, args, ends, async |tx| file_series(tx, &w, "Phone B", B).await).await?;
    assert_eq!(first["data"]["series"][0]["id"], A, "{first}");
    let listed: Vec<_> = second["data"]["series"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| s["id"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(listed, [C], "a page listed a series the page before it had passed over");
    Ok(())
}

#[tokio::test]
async fn a_series_filed_between_the_steps_is_on_no_page() -> R {
    assert_no_page_lists_a_later_series(Ends::BeforeTheRead).await
}

#[tokio::test]
async fn a_series_still_being_filed_at_the_read_is_on_no_page() -> R {
    assert_no_page_lists_a_later_series(Ends::AfterThePage).await
}

async fn assert_no_page_shows_a_later_correction(ends: Ends) -> R {
    let w = world().await?;
    next_series_id(&w, A).await?;
    let mut tx = w.db.pool.begin().await?;
    file_series(&mut tx, &w, "Phone A", A).await?;
    tx.commit().await?;
    let args = json!({"profile": "alex", "view": "series", "derived_series": A, "metric": "steps", "statistic": "sum",
                      "from": "2026-03-28", "to": "2026-03-29", "limit": 1});
    let pid = w.pid("alex");
    let (first, second) = two_pages(&w, args, ends, async |tx| {
        let days: Vec<Uuid> = sqlx::query_scalar("select id from wearable_derived_day where profile_id = $1")
            .bind(pid)
            .fetch_all(&mut *tx)
            .await?;
        assert_eq!(days.len(), 2);
        for id in days {
            let Some(day) = dw::target(&mut *tx, pid, id).await? else {
                anyhow::bail!("no such day")
            };
            dw::correct(&mut *tx, &day, Some(99.0), "Synthetic correction").await?;
        }
        Ok(())
    })
    .await?;
    let shown = |page: &Value| {
        (
            page["data"]["items"][0]["date"].clone(),
            page["data"]["items"][0]["value"].as_f64(),
        )
    };
    assert_eq!(shown(&first), (json!("2026-03-29"), Some(560.0)), "{first}");
    assert_eq!(shown(&second), (json!("2026-03-28"), Some(500.0)), "{second}");
    Ok(())
}

#[tokio::test]
async fn a_correction_made_between_the_steps_is_on_no_page() -> R {
    assert_no_page_shows_a_later_correction(Ends::BeforeTheRead).await
}

#[tokio::test]
async fn a_correction_still_being_made_at_the_read_is_on_no_page() -> R {
    assert_no_page_shows_a_later_correction(Ends::AfterThePage).await
}

async fn stored_states(w: &World) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from state_snapshot where profile_id = $1")
            .bind(w.pid("alex"))
            .fetch_one(&w.db.pool)
            .await?,
    )
}

#[tokio::test]
async fn a_status_waits_for_the_same_state_stored_by_another_request_and_goes_on() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    let mut other = w.db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *other)
        .await?;
    let page = ownhealth_rules::build_state(&mut other, w.pid("alex"), today(), None).await?;
    let mut call = std::pin::pin!(c.call("get_health_status", json!({"profile": "alex"})));
    until_it_waits(&w, pid, call.as_mut(), "the status").await?;
    other.commit().await?;
    let status = call.await?.ok();
    assert_eq!(status["data"]["state_hash"], page["state_hash"], "{status}");
    assert_eq!(stored_states(&w).await?, 1);
    assert_eq!(audited(&w, &tok).await?, ["ok"]);
    Ok(())
}

/// The call reads, then another request reads a new result and stores its state, then the call goes on.
async fn assert_the_newer_state_stays(stored_before: bool) -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    let alex = w.pid("alex");
    if stored_before {
        // the state there at the read is an older one, so that the call has one to replace
        c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
        let mut conn = w.conn().await?;
        let o = obs(
            "Colesterol LDL",
            "171",
            Some("mg/dL"),
            "ldl_c",
            Some("13457-7"),
            "2026-10-02",
        )
        .high("130");
        add_obs(&mut conn, alex, o, None).await?;
    }
    // reads go on, a write waits
    let (mut page, pid) = hold(&w, "lock table state_snapshot in exclusive mode").await?;
    let mut call = std::pin::pin!(c.call("get_health_status", json!({"profile": "alex"})));
    until_it_waits(&w, pid, call.as_mut(), "the status").await?;
    let o = obs(
        "Colesterol LDL",
        "181",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-11-02",
    )
    .high("130");
    add_obs(&mut page, alex, o, None).await?;
    let newer = ownhealth_rules::build_state(&mut page, alex, today(), None).await?;
    page.commit().await?;
    let older = call.await?.ok();
    assert_ne!(
        older["data"]["state_hash"], newer["state_hash"],
        "the new result is not in the call"
    );
    let stored: Vec<Value> = sqlx::query_scalar("select body->'state_hash' from state_snapshot where profile_id = $1")
        .bind(alex)
        .fetch_all(&w.db.pool)
        .await?;
    assert_eq!(
        stored,
        [newer["state_hash"].clone()],
        "the older state replaced the newer one"
    );
    // the next call reads the newer state, and one that finds an older state replaces it
    let next = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(next["data"]["state_hash"], newer["state_hash"]);
    Ok(())
}

#[tokio::test]
async fn an_older_state_does_not_take_the_place_of_the_first_one_stored_meanwhile() -> R {
    assert_the_newer_state_stays(false).await
}

#[tokio::test]
async fn an_older_state_does_not_replace_a_newer_one_stored_meanwhile() -> R {
    assert_the_newer_state_stays(true).await
}

#[tokio::test]
async fn a_status_replaces_the_older_state_that_was_there_at_its_read() -> R {
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    let mut conn = w.conn().await?;
    let o = obs(
        "Colesterol LDL",
        "171",
        Some("mg/dL"),
        "ldl_c",
        Some("13457-7"),
        "2026-10-02",
    )
    .high("130");
    add_obs(&mut conn, w.pid("alex"), o, None).await?;
    let now = c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    let stored: Vec<Value> = sqlx::query_scalar("select body->'state_hash' from state_snapshot where profile_id = $1")
        .bind(w.pid("alex"))
        .fetch_all(&mut *conn)
        .await?;
    assert_eq!(stored, [now["data"]["state_hash"].clone()]);
    Ok(())
}

#[tokio::test]
async fn two_statuses_at_once_on_a_day_without_a_state_both_answer() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    let (tx, _) = hold(&w, "lock table state_snapshot in exclusive mode").await?;
    let ask = || c.call("get_health_status", json!({"profile": "alex"}));
    let (one, two, released) = tokio::join!(ask(), ask(), release_when_two_wait(&w, tx));
    released?;
    let (one, two) = (one?.ok(), two?.ok());
    assert_eq!(one["data"], two["data"]);
    assert_eq!(stored_states(&w).await?, 1);
    assert_eq!(audited(&w, &tok).await?, ["ok", "ok"]);
    Ok(())
}

#[tokio::test]
async fn only_a_status_that_goes_out_stores_its_state() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    w.set_limit(&tok, "egress_bytes_per_day", 1).await?;
    let e = c
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?
        .err();
    assert_eq!(e["code"], "egress_budget_exhausted", "{e}");
    assert!(c.read_resource(STATUS).await.is_err());
    assert_eq!(stored_states(&w).await?, 0);
    w.set_limit(&tok, "egress_bytes_per_day", 1_000_000).await?;
    c.call("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert_eq!(stored_states(&w).await?, 1);
    assert_eq!(audited(&w, &tok).await?, ["denied", "denied", "ok"]);
    Ok(())
}

/// The read holds the samples, so it must not wait for a row: a deletion of the profile that holds the row can
/// wait for the samples behind the switch to partitions.
#[tokio::test]
async fn a_status_waits_for_a_locked_profile_only_when_it_has_let_go_of_the_samples() -> R {
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let mut deletion = w.db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *deletion)
        .await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(w.pid("alex"))
        .execute(&mut *deletion)
        .await?;
    let mut call = std::pin::pin!(c.call("get_health_status", json!({"profile": "alex"})));
    until_it_waits(&w, pid, call.as_mut(), "the status").await?;
    sqlx::query("lock table wearable_sample in access exclusive mode nowait")
        .execute(&mut *deletion)
        .await?;
    deletion.rollback().await?;
    call.await?.ok();
    Ok(())
}

/// The store has no transaction of a call that ended.
async fn assert_nothing_left_open(w: &World) -> R {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let open: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() \
             and pid <> pg_backend_pid() and xact_start is not null and backend_type = 'client backend'",
        )
        .fetch_one(&w.db.pool)
        .await?;
        if open == 0 {
            return Ok(());
        }
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "{open} transactions stay open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The client goes away while its answer waits for the count. The server ends the call all the same: the answer
/// it made is written down once, and no transaction stays open.
#[tokio::test]
async fn a_call_whose_client_goes_away_is_written_down_and_leaves_nothing_open() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    c.call("search_observations", ldl("alex")).await?.ok();
    let (calls, facts, bytes) = counted(&w, &tok).await?;
    let (tx, pid) = hold(&w, BEFORE_THE_AUDIT_ROW).await?;
    {
        let mut call = Box::pin(c.call_tool("search_observations", ldl("alex")));
        until_it_waits(&w, pid, call.as_mut(), "the call").await?;
    }
    tx.rollback().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while audited(&w, &tok).await?.len() < 2 {
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "the call left no audit row");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_nothing_left_open(&w).await?;
    assert_eq!(audited(&w, &tok).await?, ["ok", "ok"]);
    assert_eq!(counted(&w, &tok).await?, (calls * 2, facts * 2, bytes * 2));
    Ok(())
}

#[tokio::test]
async fn a_call_that_loses_the_store_before_its_audit_row_returns_no_data() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    c.call("search_observations", ldl("alex")).await?.ok();
    let (calls, facts_was, bytes_was) = counted(&w, &tok).await?;
    let (tx, pid) = hold(&w, BEFORE_THE_AUDIT_ROW).await?;
    let mut call = std::pin::pin!(c.call_tool("search_observations", ldl("alex")));
    until_it_waits(&w, pid, call.as_mut(), "the call").await?;
    // from a connection of its own: the pool may hand out none that is free of the call
    let mut other = PgConnection::connect_with(&w.db.pool.connect_options()).await?;
    let ended: Vec<bool> = sqlx::query_scalar(
        "select pg_terminate_backend(pid) from pg_stat_activity \
         where datname = current_database() and $1 = any(pg_blocking_pids(pid))",
    )
    .bind(pid)
    .fetch_all(&mut other)
    .await?;
    assert_eq!(ended, [true]);
    other.close().await?;
    tx.rollback().await?;
    let answer = call.await?;
    let e = answer.err();
    assert!(
        e.get("data").is_none() && facts(&answer.raw).is_empty(),
        "{}",
        answer.raw
    );
    assert!(!answer.raw.to_string().contains("Colesterol"), "{}", answer.raw);
    assert_eq!(counted(&w, &tok).await?, (calls + 1, facts_was, bytes_was));
    assert_eq!(audited(&w, &tok).await?, ["ok", "error"]);
    assert_nothing_left_open(&w).await
}

#[tokio::test]
async fn every_call_and_read_writes_one_audit_row() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    let mut rows = 0;
    for (tool, args) in [
        ("list_profiles", json!({})),
        ("get_health_status", json!({"profile": "alex"})),
        ("search_observations", ldl("alex")),
        ("get_trend", json!({"profile": "alex", "code": "13457-7"})),
        (
            "get_wearables",
            json!({"profile": "alex", "from": "2026-03-01", "to": "2026-03-02"}),
        ),
    ] {
        c.call(tool, args).await?.ok();
        rows += 1;
        assert_eq!(audited(&w, &tok).await?, vec!["ok"; rows], "{tool}");
    }
    for uri in [
        "ownhealth://profiles",
        STATUS,
        "ownhealth://profile/alex/status.md",
        "ownhealth://profile/alex/calculators",
        "ownhealth://profile/alex/access-log",
    ] {
        c.read_text(uri).await?;
        rows += 1;
        assert_eq!(audited(&w, &tok).await?, vec!["ok"; rows], "{uri}");
    }
    assert_eq!(counted(&w, &tok).await?.0, i64::try_from(rows)?);
    Ok(())
}

#[tokio::test]
async fn a_read_that_fails_inside_leaves_an_audit_row() -> R {
    let w = world().await?;
    let tok = w.tok().await?;
    let c = w.connect_real(&tok).await?;
    w.exec("alter table observation rename to observation_away").await?;
    let Err(e) = c.read_resource("ownhealth://profile/alex/calculators").await else {
        anyhow::bail!("the read had no results to read")
    };
    assert_eq!((e.code, e.message.as_str()), (-32603, "Internal error"));
    assert_eq!(audited(&w, &tok).await?, ["error"]);
    assert_eq!(counted(&w, &tok).await?, (1, 0, 0));
    Ok(())
}
