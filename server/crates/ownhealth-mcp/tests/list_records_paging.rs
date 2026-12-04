//! Narrow `list_records` requests avoid detailed source checks for unrelated visible versions
//! while preserving the old pages and withheld counts. The one test counts database queries through
//! a thread-local tracing subscriber, and tracing caches callsite interest and the maximum level
//! globally, so two such tests running at once lose events.

mod common;

use common::*;
use ownhealth_core::observations::retract_observation;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, supersede_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{
    RecordIn, RecordOptions, add_record, prepare_record_patch, retract_record, supersede_record,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

/// The source lookup of `list_records`: one row per source it checks.
const SOURCE_LOOKUP: &str = "select id, kind, document_id, import_ref from src where id = any($1)";

/// Every statement sqlx ran while the recorder was installed, with the rows it returned.
#[derive(Clone, Default)]
struct Queries(Arc<Mutex<Vec<(String, u64)>>>);

#[derive(Default)]
struct Statement {
    sql: String,
    rows: u64,
}

impl tracing::field::Visit for Statement {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if matches!(field.name(), "summary" | "db.statement") {
            self.sql.push_str(value);
            self.sql.push(' ');
        }
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "rows_returned" {
            self.rows = value;
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Queries {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut statement = Statement::default();
        event.record(&mut statement);
        if let Ok(mut all) = self.0.lock() {
            all.push((statement.sql, statement.rows));
        }
    }
}

/// One `list_records` call, and the number of sources its source lookup returned.
async fn counted(mcp: &Client, args: Value) -> anyhow::Result<(Value, u64)> {
    let queries = Queries::default();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(queries.clone()));
    tracing::callsite::rebuild_interest_cache();
    let page = mcp.call("list_records", args).await?.ok();
    drop(guard);
    let all = queries.0.lock().map(|all| all.clone()).unwrap_or_default();
    let lookups: Vec<u64> = all
        .iter()
        .filter(|(sql, _)| sql.contains(SOURCE_LOOKUP))
        .map(|(_, rows)| *rows)
        .collect();
    // A recorder that sees nothing would pass any bound below.
    anyhow::ensure!(!lookups.is_empty(), "no source lookup recorded: {all:?}");
    Ok((page, lookups.iter().sum()))
}

fn medication(w: &World, day: u32, name: &str) -> anyhow::Result<RecordIn> {
    let fields = serde_json::from_value(json!({"name": name, "started": format!("2024-01-{day:02}")}))?;
    Ok(prepare_record_patch("medication", w.pid("alex"), None, &fields)?)
}

async fn every_page(mcp: &Client, mut args: Value) -> anyhow::Result<Vec<Value>> {
    let mut rows = Vec::new();
    loop {
        let page = mcp.call("list_records", args.clone()).await?.ok();
        assert_ne!(page["budget"]["truncated"], true, "{page}");
        let records = page["data"]["records"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("records"))?;
        rows.extend(records.iter().cloned());
        match page["next_cursor"].as_str() {
            Some(cursor) => args["cursor"] = json!(cursor),
            None => return Ok(rows),
        }
    }
}

fn name(row: &Value) -> &str {
    row["fields"]["name"]["text"].as_str().unwrap_or_default()
}

fn ids(rows: &[Value]) -> Vec<Value> {
    rows.iter().map(|row| row["id"].clone()).collect()
}

const WINDOWS: [(Option<&str>, Option<&str>); 3] = [
    (None, None),
    (Some("2024-01-03"), Some("2024-01-05")),
    (Some("2024-01-09"), None),
];

/// Expected results from the fixtures under the original visibility-before-filter contract.
/// The fixture versions are inserted oldest first.
async fn same_pages_as_before(mcp: &Client, kind: &str, prefix: &str, versions: &[(Uuid, u32, &str)]) -> R {
    for lifecycle in ["current", "history", "all"] {
        for (from, to) in WINDOWS {
            let mut args = json!({"profile": "alex", "kind": kind, "lifecycle": lifecycle, "limit": 2});
            if let Some(from) = from {
                args["from"] = json!(from);
            }
            if let Some(to) = to {
                args["to"] = json!(to);
            }
            let expected: Vec<Value> = versions
                .iter()
                .rev()
                .filter(|(_, _, status)| lifecycle == "all" || (lifecycle == "current") == (*status == "current"))
                .filter(|(_, day, _)| {
                    let date = format!("2024-01-{day:02}");
                    from.is_none_or(|from| date.as_str() >= from) && to.is_none_or(|to| date.as_str() <= to)
                })
                .map(|(id, _, status)| json!([id, status]))
                .collect();
            let paged: Vec<_> = every_page(mcp, args)
                .await?
                .into_iter()
                .filter(|row| name(row).starts_with(prefix))
                .map(|row| json!([row["id"], row["lifecycle"]]))
                .collect();
            assert_eq!(paged, expected, "{kind} {lifecycle} {from:?} {to:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn narrow_pages_avoid_unrelated_source_checks_and_preserve_results() -> R {
    clinical().await?;
    observations().await?;
    a_hidden_bad_timestamp_does_not_fail_the_call().await?;
    a_refused_bad_timestamp_does_not_fail_the_call().await?;
    a_filtered_out_bad_timestamp_does_not_fail_the_call().await
}

/// Store a recorded_at whose year fits Postgres but whose JSON form falls outside RFC 3339.
async fn break_recorded_at(w: &World, id: Uuid) -> R {
    w.exec(&format!(
        "alter table medication_statement disable trigger user;
         update medication_statement set recorded_at = '0002-01-01 BC' where id = '{id}';
         alter table medication_statement enable trigger user;"
    ))
    .await?;
    Ok(())
}

/// The source passes the provider and document checks; only the citation gate refuses it.
async fn a_refused_bad_timestamp_does_not_fail_the_call() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let mut conn = w.conn().await?;
    let refused = add_record(
        &mut conn,
        &medication(&w, 16, "Synthetic refused medication")?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?;
    let survey = ObservationIn::from_json(json!({
        "profile_id": w.pid("alex"), "category": "survey", "source_kind": "self_reported",
        "printed_name": "Synthetic survey", "printed_value": "3", "alias_group": "synthetic_survey",
        "derivation_version": "test", "effective_at": "2024-01-16T12:00:00Z",
        "sensitivity": ["mental_health"]
    }))?;
    commit_observation(
        &mut conn,
        &survey,
        &SrcRef::Id(refused.src_id.clone()),
        CommitOptions::new("person"),
    )
    .await?;
    break_recorded_at(&w, refused.id).await?;
    let page = mcp
        .call("list_records", json!({"profile": "alex", "kind": "medication"}))
        .await?
        .ok();
    assert!(!ids(page["data"]["records"].as_array().map_or(&[][..], Vec::as_slice)).contains(&json!(refused.id)));
    assert_eq!(page["withheld"]["sensitive"], 1, "{page}");
    Ok(())
}

/// A readable row with a bad timestamp fails only the requests whose filters select it.
async fn a_filtered_out_bad_timestamp_does_not_fail_the_call() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let source = || SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let broken = add_record(
        &mut conn,
        &medication(&w, 17, "Synthetic broken medication")?,
        &source(),
        RecordOptions::new("person"),
    )
    .await?;
    let other = add_record(
        &mut conn,
        &medication(&w, 18, "Synthetic other medication")?,
        &source(),
        RecordOptions::new("person"),
    )
    .await?;
    break_recorded_at(&w, broken.id).await?;
    for (args, kept) in [
        (json!({"id": other.id}), Some(&other.id)),
        (json!({"lifecycle": "history"}), None),
        (json!({"from": "2024-01-18"}), Some(&other.id)),
        (json!({"to": "2024-01-16"}), None),
    ] {
        let mut args = args;
        args["profile"] = json!("alex");
        args["kind"] = json!("medication");
        let page = mcp.call("list_records", args.clone()).await?.ok();
        let shown = ids(page["data"]["records"].as_array().map_or(&[][..], Vec::as_slice));
        assert!(!shown.contains(&json!(broken.id)), "{args} {page}");
        if let Some(kept) = kept {
            assert!(shown.contains(&json!(kept)), "{args} {page}");
        }
    }
    // A request that selects the row still fails rather than drop it silently.
    for args in [
        json!({"profile": "alex", "kind": "medication"}),
        json!({"profile": "alex", "kind": "medication", "id": broken.id}),
    ] {
        mcp.call("list_records", args).await?.err();
    }
    Ok(())
}

async fn clinical() -> R {
    let w = world().await?;
    let owner = w.tok().await?;
    let limited = w.tok_scopes(without(&["read:sensitive"])).await?;
    // Paging every filter two rows at a time makes more calls than the default burst allows.
    w.set_limit(&owner, "rate_per_min", 1_000_000).await?;
    w.set_limit(&limited, "rate_per_min", 1_000_000).await?;
    let mcp = w.connect(&owner).await?;
    let narrow = w.connect(&limited).await?;
    let mut conn = w.conn().await?;
    let source = || SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let mut versions = Vec::new();
    // 12 synthetic medications: days 1-8 corrected twice, days 11-12 retracted. 28 versions.
    for day in 1..=12 {
        let first = medication(&w, day, &format!("Synthetic medication {day}"))?;
        let mut id = add_record(&mut conn, &first, &source(), RecordOptions::new("person"))
            .await?
            .id;
        if day <= 8 {
            for revision in 1..=2 {
                versions.push((id, day, "superseded"));
                let next = medication(&w, day, &format!("Synthetic medication {day} revision {revision}"))?;
                id = supersede_record(&mut conn, id, &next, &source(), "person", "Synthetic correction")
                    .await?
                    .id;
            }
        }
        if day >= 11 {
            retract_record(&mut conn, "medication", id, "Synthetic retraction").await?;
            versions.push((id, day, "retracted"));
        } else {
            versions.push((id, day, "current"));
        }
    }
    // Two versions whose source also carries a sensitive survey, which the gate withholds from a
    // token without read:sensitive: day 13's first (superseded) version and day 14's only one.
    let mut hidden = Vec::new();
    let shared = |src_id: String| {
        ObservationIn::from_json(json!({
            "profile_id": w.pid("alex"), "category": "survey", "source_kind": "self_reported",
            "printed_name": "Synthetic survey", "printed_value": "3", "alias_group": "synthetic_survey",
            "derivation_version": "test", "effective_at": "2024-01-13T12:00:00Z",
            "sensitivity": ["mental_health"]
        }))
        .map(|row| (row, SrcRef::Id(src_id)))
    };
    let day13 = add_record(
        &mut conn,
        &medication(&w, 13, "Synthetic medication 13")?,
        &source(),
        RecordOptions::new("person"),
    )
    .await?;
    let (row, src) = shared(day13.src_id.clone())?;
    commit_observation(&mut conn, &row, &src, CommitOptions::new("person")).await?;
    hidden.push(json!(day13.id));
    versions.push((day13.id, 13, "superseded"));
    let next = medication(&w, 13, "Synthetic medication 13 revision 1")?;
    let day13 = supersede_record(&mut conn, day13.id, &next, &source(), "person", "Synthetic correction").await?;
    versions.push((day13.id, 13, "current"));
    let day14 = add_record(
        &mut conn,
        &medication(&w, 14, "Synthetic medication 14")?,
        &source(),
        RecordOptions::new("person"),
    )
    .await?;
    let (row, src) = shared(day14.src_id.clone())?;
    commit_observation(&mut conn, &row, &src, CommitOptions::new("person")).await?;
    hidden.push(json!(day14.id));

    versions.push((day14.id, 14, "current"));

    assert_eq!(versions.len(), 31);
    same_pages_as_before(&mcp, "medication", "Synthetic medication", &versions).await?;

    // The limited token: hidden versions are skipped and the cursors step over them.
    versions.retain(|(id, _, _)| !hidden.contains(&json!(id)));
    same_pages_as_before(&narrow, "medication", "Synthetic medication", &versions).await?;
    for id in &hidden {
        let reply = narrow
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "medication", "id": id, "lifecycle": "all"}),
            )
            .await?;
        assert_eq!(reply.err()["code"], "unknown");
    }
    let window = |lifecycle: &str| {
        json!({"profile": "alex", "kind": "medication", "lifecycle": lifecycle,
               "from": "2024-01-13", "to": "2024-01-14", "limit": 1})
    };
    let page = narrow.call("list_records", window("current")).await?.ok();
    assert_eq!(
        ids(page["data"]["records"].as_array().map_or(&[][..], Vec::as_slice)),
        vec![json!(day13.id)]
    );
    assert!(page["next_cursor"].is_null(), "{page}");

    // The source lookup sees only the versions the filters keep: 3 for days 3 to 5, where the
    // whole history (31 synthetic versions and the world's own) used to reach it on every page.
    let (page, checked) = counted(
        &mcp,
        json!({"profile": "alex", "kind": "medication", "from": "2024-01-03", "to": "2024-01-05", "limit": 1}),
    )
    .await?;
    assert_eq!(page["data"]["records"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(checked, 3);
    let (_, checked) = counted(&narrow, window("all")).await?;
    assert_eq!(checked, 3);

    // The old aggregate stays stable across id, date, lifecycle, and cursor filters.
    for mut args in [
        json!({"profile": "alex", "kind": "medication", "id": day13.id}),
        window("current"),
        window("history"),
        window("all"),
        json!({"profile": "alex", "kind": "medication", "lifecycle": "all", "limit": 2}),
    ] {
        loop {
            let page = narrow.call("list_records", args.clone()).await?.ok();
            assert_eq!(page["withheld"]["sensitive"], 2, "{args} {page}");
            let Some(cursor) = page["next_cursor"].as_str() else {
                break;
            };
            args["cursor"] = json!(cursor);
        }
    }
    Ok(())
}

async fn observations() -> R {
    let w = world().await?;
    let owner = w.tok().await?;
    w.set_limit(&owner, "rate_per_min", 1_000_000).await?;
    let mcp = w.connect(&owner).await?;
    let mut conn = w.conn().await?;
    let device = |provider: &str, day: u32, label: &str| -> anyhow::Result<ObservationIn> {
        Ok(ObservationIn::from_json(json!({
            "profile_id": w.pid("alex"), "category": "activity", "source_kind": "device",
            "printed_name": format!("Synthetic {provider} {day}{label}"), "printed_value": "8",
            "alias_group": "synthetic_steps", "derivation_version": "test",
            "effective_at": format!("2024-01-{day:02}T12:00:00Z")
        }))?)
    };
    let manual = || SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let mut hidden = Vec::new();
    let mut versions = Vec::new();
    // Polar is served to agents, Oura is not. A correction of an Oura row keeps Oura's verdict
    // through its own manual source (the device-correction walk), so it stays hidden too.
    for (provider, days) in [("polar", 1..=10), ("oura", 1..=3)] {
        for day in days {
            let source = SrcRef::New(SrcIn {
                import_ref: Some(format!("{provider}:synthetic-{day}")),
                ..SrcIn::new("device")
            });
            let mut id = commit_observation(
                &mut conn,
                &device(provider, day, "")?,
                &source,
                CommitOptions::new("import"),
            )
            .await?
            .id;
            if day <= 2 {
                if provider == "polar" {
                    versions.push((id, day, "superseded"));
                }
                id = supersede_observation(
                    &mut conn,
                    id,
                    &device(provider, day, " corrected")?,
                    &manual(),
                    "person",
                    "Synthetic correction",
                    None,
                )
                .await?
                .id;
            }
            let retracted = day == 3 || day == 10;
            if retracted {
                retract_observation(&mut conn, id, "Synthetic retraction").await?;
            }
            if provider == "oura" {
                hidden.push(json!(id));
            } else {
                versions.push((id, day, if retracted { "retracted" } else { "current" }));
            }
        }
    }

    assert_eq!(versions.len(), 12);
    same_pages_as_before(&mcp, "observation", "Synthetic ", &versions).await?;
    for id in &hidden {
        let reply = mcp
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "observation", "id": id, "lifecycle": "all"}),
            )
            .await?;
        assert_eq!(reply.err()["code"], "unknown");
    }

    let (page, checked) = counted(
        &mcp,
        json!({"profile": "alex", "kind": "observation", "from": "2024-01-04", "to": "2024-01-05"}),
    )
    .await?;
    let shown: Vec<&str> = page["data"]["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(name)
        .filter(|name| name.starts_with("Synthetic"))
        .collect();
    assert_eq!(shown, ["Synthetic polar 5", "Synthetic polar 4"], "{page}");
    assert_eq!(
        checked,
        page["data"]["records"].as_array().map_or(0, Vec::len) as u64,
        "{page}"
    );
    Ok(())
}

async fn a_hidden_bad_timestamp_does_not_fail_the_call() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let source = SrcRef::New(SrcIn {
        import_ref: Some("oura:synthetic".into()),
        ..SrcIn::new("device")
    });
    let hidden = add_record(
        &mut conn,
        &medication(&w, 15, "Synthetic hidden medication")?,
        &source,
        RecordOptions::new("person"),
    )
    .await?;
    break_recorded_at(&w, hidden.id).await?;
    let page = mcp
        .call("list_records", json!({"profile": "alex", "kind": "medication"}))
        .await?
        .ok();
    assert!(page["data"]["records"].is_array(), "{page}");
    assert!(!ids(page["data"]["records"].as_array().map_or(&[][..], Vec::as_slice)).contains(&json!(hidden.id)));
    Ok(())
}
