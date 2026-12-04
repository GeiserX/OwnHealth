//! `list_records` runs its source checks only on the versions a request selects, and pages the
//! same rows as before. Its own test binary with one test: it counts the database queries through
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

fn keeps_lifecycle(lifecycle: &str, row: &Value) -> bool {
    lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current")
}

/// Every lifecycle and date filter, paged two rows at a time, returns exactly the matching rows of
/// the unfiltered list in the same order. With no filter every version reaches the source checks,
/// as it did before, so the unfiltered list is the reference.
async fn same_pages_as_unfiltered(mcp: &Client, all: &[Value]) -> R {
    for lifecycle in ["current", "history", "all"] {
        for (from, to) in WINDOWS {
            let mut args = json!({"profile": "alex", "kind": "medication", "lifecycle": lifecycle, "limit": 2});
            if let Some(from) = from {
                args["from"] = json!(from);
            }
            if let Some(to) = to {
                args["to"] = json!(to);
            }
            let paged = every_page(mcp, args).await?;
            let expected: Vec<Value> = all
                .iter()
                .filter(|row| keeps_lifecycle(lifecycle, row))
                .filter(|row| {
                    let started = row["fields"]["started"].as_str().unwrap_or_default();
                    from.is_none_or(|from| started >= from) && to.is_none_or(|to| started <= to)
                })
                .cloned()
                .collect();
            assert!(!expected.is_empty(), "{lifecycle} {from:?} {to:?}");
            assert_eq!(paged, expected, "{lifecycle} {from:?} {to:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn source_checks_run_only_on_the_versions_a_request_selects() -> R {
    clinical().await?;
    observations().await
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
    // 12 synthetic medications: days 1-8 corrected twice, days 11-12 retracted. 28 versions.
    for day in 1..=12 {
        let first = medication(&w, day, &format!("Synthetic medication {day}"))?;
        let mut id = add_record(&mut conn, &first, &source(), RecordOptions::new("person"))
            .await?
            .id;
        if day <= 8 {
            for revision in 1..=2 {
                let next = medication(&w, day, &format!("Synthetic medication {day} revision {revision}"))?;
                id = supersede_record(&mut conn, id, &next, &source(), "person", "Synthetic correction")
                    .await?
                    .id;
            }
        }
        if day >= 11 {
            retract_record(&mut conn, "medication", id, "Synthetic retraction").await?;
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
    let next = medication(&w, 13, "Synthetic medication 13 revision 1")?;
    let day13 = supersede_record(&mut conn, day13.id, &next, &source(), "person", "Synthetic correction").await?;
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

    let all = every_page(
        &mcp,
        json!({"profile": "alex", "kind": "medication", "lifecycle": "all", "limit": 5}),
    )
    .await?;
    let ours: Vec<&Value> = all
        .iter()
        .filter(|row| name(row).starts_with("Synthetic medication"))
        .collect();
    assert_eq!(ours.len(), 31);
    let lifecycles = |wanted: &str| ours.iter().filter(|row| row["lifecycle"] == wanted).count();
    assert_eq!(
        (lifecycles("current"), lifecycles("superseded"), lifecycles("retracted")),
        (12, 17, 2)
    );
    same_pages_as_unfiltered(&mcp, &all).await?;

    // The limited token: hidden versions are skipped and the cursors step over them.
    let limited_all = every_page(
        &narrow,
        json!({"profile": "alex", "kind": "medication", "lifecycle": "all", "limit": 5}),
    )
    .await?;
    let visible_ours: Vec<Value> = ours
        .iter()
        .filter(|row| !hidden.contains(&row["id"]))
        .map(|row| row["id"].clone())
        .collect();
    let limited_ours: Vec<Value> = limited_all
        .iter()
        .filter(|row| name(row).starts_with("Synthetic medication"))
        .map(|row| row["id"].clone())
        .collect();
    assert_eq!(limited_ours, visible_ours);
    same_pages_as_unfiltered(&narrow, &limited_all).await?;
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

    // `withheld` counts the hidden versions among those the request selects, not the whole
    // history: none for one visible record, one per lifecycle in the day 13-14 window.
    for (args, expected) in [
        (json!({"profile": "alex", "kind": "medication", "id": day13.id}), 0),
        (window("current"), 1),
        (window("history"), 1),
        (window("all"), 2),
    ] {
        let page = narrow.call("list_records", args.clone()).await?.ok();
        assert_eq!(page["withheld"]["sensitive"], expected, "{args} {page}");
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
            if day == 3 || day == 10 {
                retract_observation(&mut conn, id, "Synthetic retraction").await?;
            }
            if provider == "oura" {
                hidden.push(json!(id));
            }
        }
    }

    let all = every_page(
        &mcp,
        json!({"profile": "alex", "kind": "observation", "lifecycle": "all", "limit": 5}),
    )
    .await?;
    assert!(!all.iter().any(|row| name(row).starts_with("Synthetic oura")));
    let ours: Vec<&Value> = all
        .iter()
        .filter(|row| name(row).starts_with("Synthetic polar"))
        .collect();
    let lifecycles = |wanted: &str| ours.iter().filter(|row| row["lifecycle"] == wanted).count();
    assert_eq!(
        (lifecycles("current"), lifecycles("superseded"), lifecycles("retracted")),
        (8, 2, 2)
    );
    let day = |row: &Value| -> String {
        let n: u32 = name(row)
            .trim_start_matches("Synthetic polar ")
            .split(' ')
            .next()
            .and_then(|day| day.parse().ok())
            .unwrap_or_default();
        format!("2024-01-{n:02}")
    };
    for lifecycle in ["current", "history", "all"] {
        for (from, to) in WINDOWS {
            let mut args = json!({"profile": "alex", "kind": "observation", "lifecycle": lifecycle, "limit": 2});
            if let Some(from) = from {
                args["from"] = json!(from);
            }
            if let Some(to) = to {
                args["to"] = json!(to);
            }
            let paged: Vec<Value> = every_page(&mcp, args)
                .await?
                .into_iter()
                .filter(|row| name(row).starts_with("Synthetic polar"))
                .collect();
            let expected: Vec<Value> = ours
                .iter()
                .filter(|row| keeps_lifecycle(lifecycle, row))
                .filter(|row| {
                    let day = day(row);
                    from.is_none_or(|from| day.as_str() >= from) && to.is_none_or(|to| day.as_str() <= to)
                })
                .map(|row| (*row).clone())
                .collect();
            assert!(!expected.is_empty(), "{lifecycle} {from:?} {to:?}");
            assert_eq!(paged, expected, "{lifecycle} {from:?} {to:?}");
        }
    }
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
