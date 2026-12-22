//! The medication lane through `propose`: the schedule an agent proposes reaches the record, a
//! supplement is a supplement, and a change keeps what the old version had (codes, prescriber).

mod common;

use common::*;
use ownhealth_core::access::scope_set;
use ownhealth_core::review;
use serde_json::{Value, json};
use uuid::Uuid;

async fn accept(w: &World, answer: &Value) -> anyhow::Result<Vec<Uuid>> {
    let handle = answer["data"]["proposal_id"].as_str().unwrap_or_default();
    let id: Uuid = sqlx::query_scalar("select id from review_item where replace(id::text, '-', '') like $1")
        .bind(format!("{}%", &handle[5..]))
        .fetch_one(&w.db.pool)
        .await?;
    let mut conn = w.conn().await?;
    Ok(review::accept(&mut conn, id, w.user("alex"), None).await?)
}

async fn row(w: &World, id: Uuid) -> anyhow::Result<Value> {
    Ok(
        sqlx::query_scalar("select to_jsonb(m) from medication_statement m where id = $1")
            .bind(id)
            .fetch_one(&w.db.pool)
            .await?,
    )
}

#[tokio::test]
async fn start_with_schedule_keeps_the_schedule() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let p = |payload: Value| json!({"profile": "alex", "kind": "medication", "payload": payload});
    let started = c
        .call_tool(
            "propose",
            p(
                json!({"action": "start", "name": "Metformin 850 mg", "dose": "1 tablet",
                     "schedule": "twice daily", "prescriber": "Dr. Synthetic", "date": "2026-11-01"}),
            ),
        )
        .await?
        .ok();
    let ids = accept(&w, &started).await?;
    let m = row(&w, ids[0]).await?;
    assert_eq!(
        (&m["dose_text"], &m["schedule_text"], &m["prescriber"], &m["kind"]),
        (
            &json!("1 tablet"),
            &json!("twice daily"),
            &json!("Dr. Synthetic"),
            &json!("medication")
        )
    );

    let supplement = c
        .call_tool(
            "propose",
            p(
                json!({"action": "start", "kind": "supplement", "name": "Vitamin D3 1000 IU",
                     "schedule": "once a day", "date": "2026-11-01"}),
            ),
        )
        .await?
        .ok();
    let m = row(&w, accept(&w, &supplement).await?[0]).await?;
    assert_eq!(
        (&m["kind"], &m["schedule_text"]),
        (&json!("supplement"), &json!("once a day"))
    );

    let e = c
        .call_tool(
            "propose",
            p(json!({"action": "start", "kind": "vitamin", "name": "X", "date": "2026-11-01"})),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn change_sets_the_schedule_and_keeps_the_rest() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let codes = json!([{"system": "http://www.whocc.no/atc", "code": "A02BC01"}]);
    add_record_json(
        &mut conn,
        "medication",
        json!({"profile_id": alex, "name": "Omeprazole", "strength": "20 mg", "started": "2026-04-01",
               "prescriber": "Dr. Synthetic", "codes": codes, "sensitivity": ["sexual_health"],
               "effective_at": "2026-04-01T09:00:00+00:00"}),
        alex,
    )
    .await?;
    let old_id: Uuid =
        sqlx::query_scalar("select id from medication_statement where profile_id = $1 and name = 'Omeprazole'")
            .bind(alex)
            .fetch_one(&mut *conn)
            .await?;
    drop(conn);
    let restricted = w.tok_scopes(scope_set(["read:records", "write:propose"])).await?;
    let hidden = w
        .connect(&restricted)
        .await?
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "medication",
                   "payload": {"action": "stop", "name": "Omeprazole", "date": "2026-11-01"}}),
        )
        .await?
        .ok();
    assert_eq!(hidden["data"]["checks"][0]["ok"], false, "{hidden}");

    let c = w.connect(&w.tok().await?).await?;
    let changed = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "medication",
                   "payload": {"action": "change", "name": "Omeprazole", "schedule": "before breakfast", "date": "2026-11-01",
                               "reason": "moved to the morning"}}),
        )
        .await?
        .ok();
    assert_eq!(changed["data"]["checks"][0]["ok"], true, "{changed}");
    let m = row(&w, accept(&w, &changed).await?[0]).await?;
    assert_eq!(
        (&m["schedule_text"], &m["prescriber"], &m["codes"], &m["strength"]),
        (
            &json!("before breakfast"),
            &json!("Dr. Synthetic"),
            &codes,
            &json!("20 mg")
        )
    );
    assert_eq!(
        m["sensitivity"],
        json!(["sexual_health"]),
        "a change keeps the sensitivity flag"
    );
    assert!(!m["effective_at"].is_null(), "a change keeps effective_at");
    let old = row(&w, old_id).await?;
    assert_eq!(old["status_reason"], "agent proposal change: moved to the morning");

    let stopped = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "medication",
                   "payload": {"action": "stop", "name": "Omeprazole", "date": "2026-11-09",
                               "reason": "symptoms resolved"}}),
        )
        .await?
        .ok();
    let after = accept(&w, &stopped).await?[0];
    let m = row(&w, after).await?;
    assert_eq!(
        (&m["med_status"], &m["sensitivity"]),
        (&json!("stopped"), &json!(["sexual_health"]))
    );
    let prev: Value = sqlx::query_scalar("select to_jsonb(m) from medication_statement m where id = (select supersedes from medication_statement where id = $1)")
        .bind(after)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(prev["status_reason"], "agent proposal stop: symptoms resolved");
    Ok(())
}

/// A person accepts a proposed schedule text as the whole schedule: the saved days and times go with the
/// text they belonged to, and the version it replaces keeps them. The stored proposal says so for the
/// review card. A change that leaves the text as it is keeps them.
#[tokio::test]
async fn a_new_schedule_text_clears_the_saved_days_and_times() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let weekly = json!({"days": ["mon"], "times": ["08:00"]});
    let mut conn = w.conn().await?;
    add_record_json(
        &mut conn,
        "medication",
        json!({"profile_id": alex, "name": "Methotrexate", "started": "2026-04-01",
               "schedule_text": "Mondays at 8", "schedule": weekly}),
        alex,
    )
    .await?;
    drop(conn);
    let c = w.connect(&w.tok().await?).await?;
    let change = async |fields: Value| -> anyhow::Result<(Value, Value)> {
        let mut payload = json!({"action": "change", "name": "Methotrexate", "date": "2026-11-01"});
        for (k, v) in fields.as_object().into_iter().flatten() {
            payload[k] = v.clone();
        }
        let answer = c
            .call_tool(
                "propose",
                json!({"profile": "alex", "kind": "medication", "payload": payload}),
            )
            .await?
            .ok();
        let new = row(&w, accept(&w, &answer).await?[0]).await?;
        let told: Value = sqlx::query_scalar(
            "select coalesce(payload->'clears_schedule', 'null'::jsonb) from review_item \
             where kind = 'agent_proposal' order by created_at desc limit 1",
        )
        .fetch_one(&w.db.pool)
        .await?;
        Ok((new, told))
    };

    for kept in [
        json!({"dose": "10 mg"}),
        json!({"dose": "12.5 mg", "schedule": " Mondays at 8 "}),
    ] {
        let (new, told) = change(kept.clone()).await?;
        assert_eq!((&new["schedule"], &told), (&weekly, &Value::Null), "{kept}");
    }
    let (new, told) = change(json!({"schedule": "Fridays at 20:00"})).await?;
    assert_eq!(
        (&new["schedule_text"], &new["schedule"], &new["dose_text"]),
        (&json!("Fridays at 20:00"), &Value::Null, &json!("12.5 mg"))
    );
    assert_eq!(told, json!(true), "the review card can say it");
    let old: Uuid = serde_json::from_value(new["supersedes"].clone())?;
    assert_eq!(row(&w, old).await?["schedule"], weekly, "the replaced version keeps it");
    Ok(())
}

#[tokio::test]
async fn a_stop_by_name_changes_only_the_named_medication() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    for (name, kind, strength) in [
        ("ExampleMed", "medication", "10 mg"),
        ("ExampleMed XR", "medication", "50 mg"),
        ("Synthetiprazole", "medication", "10 mg"),
        ("Synthetiprazole", "medication", "20 mg"),
        ("Samplezinc", "medication", "5 mg"),
        ("Samplezinc", "supplement", "5 mg"),
    ] {
        add_record_json(
            &mut conn,
            "medication",
            json!({"profile_id": alex, "kind": kind, "name": name, "strength": strength, "started": "2026-04-01"}),
            alex,
        )
        .await?;
    }
    drop(conn);
    let c = w.connect(&w.tok().await?).await?;
    let stop = |name: &str, kind: Option<&str>| {
        let mut payload = json!({"action": "stop", "name": name, "date": "2026-11-01"});
        if let Some(kind) = kind {
            payload["kind"] = json!(kind);
        }
        json!({"profile": "alex", "kind": "medication", "payload": payload})
    };
    let pool = &w.db.pool;
    let current = |name: &'static str| async move {
        sqlx::query_scalar::<_, String>(
            "select med_status || ':' || kind from medication_statement \
             where profile_id = $1 and name = $2 and status = 'current' order by kind, strength",
        )
        .bind(alex)
        .bind(name)
        .fetch_all(pool)
        .await
    };

    // A single substring hit in either direction is still a different name.
    for name in ["ExampleMed XR Plus", "ExampleMed X", "XR"] {
        let a = c.call_tool("propose", stop(name, None)).await?.ok();
        assert_eq!(a["data"]["checks"][0]["ok"], false, "{a}");
        assert!(a["data"]["matched"].is_null(), "{a}");
        assert!(accept(&w, &a).await.is_err());
    }

    // the exact name wins over the shorter name that sorts first
    let xr = c.call_tool("propose", stop("ExampleMed XR", None)).await?.ok();
    assert_eq!(xr["data"]["checks"][0]["ok"], true, "{xr}");
    assert_eq!(xr["data"]["matched"]["name"]["text"], "ExampleMed XR", "{xr}");
    assert!(xr["data"]["matched"]["version"].is_string(), "{xr}");
    accept(&w, &xr).await?;
    assert_eq!(current("ExampleMed XR").await?, ["stopped:medication"]);
    assert_eq!(current("ExampleMed").await?, ["active:medication"]);

    // two rows with the same name, or a same-name supplement, are ambiguous: nothing is picked
    for (name, kind) in [("Synthetiprazole", None), ("Samplezinc", None)] {
        let a = c.call_tool("propose", stop(name, kind)).await?.ok();
        assert_eq!(a["data"]["checks"][0]["ok"], false, "{a}");
        assert_eq!(a["data"]["checks"][0]["reason"], "conflict", "{a}");
        assert!(a["data"]["matched"].is_null(), "{a}");
        assert!(accept(&w, &a).await.is_err());
    }
    assert_eq!(
        current("Synthetiprazole").await?,
        ["active:medication", "active:medication"]
    );

    // the kind tells the medication from the supplement
    let zinc = c
        .call_tool("propose", stop("Samplezinc", Some("supplement")))
        .await?
        .ok();
    assert_eq!(zinc["data"]["checks"][0]["ok"], true, "{zinc}");
    accept(&w, &zinc).await?;
    assert_eq!(
        current("Samplezinc").await?,
        ["active:medication", "stopped:supplement"]
    );
    Ok(())
}

/// A retry that finds the open proposal reports the match that proposal holds: when a second
/// same-name record went away meanwhile, the open item takes the new match, so approval stops the
/// record the answer named.
#[tokio::test]
async fn a_retry_reports_only_the_match_the_open_proposal_holds() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let mut ids = Vec::new(); // their sources
    for strength in ["10 mg", "20 mg"] {
        let id = add_record_json(
            &mut conn,
            "medication",
            json!({"profile_id": alex, "kind": "medication", "name": "Synthemed Retry", "strength": strength,
                   "started": "2026-04-01"}),
            alex,
        )
        .await?;
        ids.push(id);
    }
    let c = w.connect(&w.tok().await?).await?;
    let args = json!({"profile": "alex", "kind": "medication",
                      "payload": {"action": "stop", "name": "Synthemed Retry", "date": "2026-11-01"}});
    let first = c.call_tool("propose", args.clone()).await?.ok();
    assert_eq!(first["data"]["checks"][0]["reason"], "conflict", "{first}");
    assert!(first["data"]["matched"].is_null(), "{first}");

    sqlx::query("update medication_statement set status = 'retracted' where src_id = $1")
        .bind(&ids[1])
        .execute(&mut *conn)
        .await?;
    let retry = c.call_tool("propose", args).await?.ok();
    assert_eq!(retry["data"]["proposal_id"], first["data"]["proposal_id"], "{retry}");
    assert_eq!(retry["data"]["checks"][0]["ok"], true, "{retry}");
    assert_eq!(retry["data"]["matched"]["name"]["text"], "Synthemed Retry", "{retry}");
    // approval stops the medication the retry named
    accept(&w, &retry).await?;
    let stopped: Vec<String> = sqlx::query_scalar(
        "select med_status from medication_statement where profile_id = $1 and name = 'Synthemed Retry' \
         and status = 'current'",
    )
    .bind(alex)
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(stopped, ["stopped"]);
    Ok(())
}

/// A replay keeps its receipt and review status, but what it said about the profile's records
/// follows the current grant: without read:records it names no medication.
#[tokio::test]
async fn a_replay_names_the_matched_medication_only_while_the_token_reads_records() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    add_record_json(
        &mut *w.conn().await?,
        "medication",
        json!({"profile_id": alex, "kind": "medication", "name": "Synthemed Replay", "started": "2026-04-01"}),
        alex,
    )
    .await?;
    let token = w.tok().await?;
    let c = w.connect(&token).await?;
    let args = json!({"profile": "alex", "kind": "medication", "request_id": Uuid::new_v4(),
                      "payload": {"action": "stop", "name": "Synthemed Replay", "date": "2026-11-01"}});
    let first = c.call_tool("propose", args.clone()).await?.ok();
    assert_eq!(first["data"]["checks"][0]["ok"], true, "{first}");
    assert!(first["data"]["matched"]["id"].is_string(), "{first}");

    sqlx::query("update api_token set scopes = array_remove(scopes, 'read:records') where id = $1")
        .bind(w.token_id(&token).await?)
        .execute(&w.db.pool)
        .await?;
    let replay = c.call_tool("propose", args).await?.ok();
    assert_eq!(replay["data"]["replayed"], true, "{replay}");
    assert_eq!(replay["data"]["proposal_id"], first["data"]["proposal_id"]);
    assert_eq!(replay["data"]["review_status"], "open", "{replay}");
    assert!(replay["data"].get("matched").is_none(), "{replay}");
    assert_eq!(
        replay["data"]["checks"][0],
        json!({"name": "medication_found", "ok": false, "reason": "unmapped",
               "detail": "not checked: needs read:records"}),
        "{replay}"
    );
    Ok(())
}
