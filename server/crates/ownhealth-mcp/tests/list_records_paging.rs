//! `list_records` runs its source checks only on the versions a request selects, and pages the
//! same rows as before. Its own test binary: tracing caches callsite interest globally, so a test
//! that installs a thread-local subscriber races with any other test in the same binary.

mod common;

use common::*;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{
    RecordIn, RecordOptions, add_record, prepare_record_patch, retract_record, supersede_record,
};
use serde_json::{Value, json};

/// A writer the test reads back.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut v) = self.0.lock() {
            v.extend_from_slice(b);
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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

#[tokio::test]
async fn source_checks_run_only_on_the_versions_a_page_selects() -> R {
    let w = world().await?;
    let token = w.tok().await?;
    // Paging every filter two rows at a time makes more calls than the default burst allows.
    w.set_limit(&token, "rate_per_min", 1_000_000).await?;
    let mcp = w.connect(&token).await?;
    let mut conn = w.conn().await?;
    // 12 synthetic medications: days 1-8 corrected twice, days 11-12 retracted. 28 versions.
    for day in 1..=12 {
        let source = || SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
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

    let out = Captured::default();
    let writer = out.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let page = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "medication", "from": "2024-01-03", "to": "2024-01-05", "limit": 1}),
        )
        .await?
        .ok();
    drop(second);
    drop(guard);
    assert_eq!(page["data"]["records"].as_array().map(Vec::len), Some(1), "{page}");
    let text = String::from_utf8(out.0.lock().map(|v| v.clone()).unwrap_or_default())?;
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("list_records: source checks"))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");

    let all = every_page(
        &mcp,
        json!({"profile": "alex", "kind": "medication", "lifecycle": "all", "limit": 5}),
    )
    .await?;
    // Three current versions match; every other version of the profile (the 28 above and the
    // world's own) never reaches the source or document checks.
    assert!(lines[0].contains(&format!("loaded={}", all.len())), "{text}");
    assert!(lines[0].contains("checked=3"), "{text}");
    let ours: Vec<&Value> = all
        .iter()
        .filter(|row| {
            row["fields"]["name"]["text"]
                .as_str()
                .is_some_and(|name| name.starts_with("Synthetic medication"))
        })
        .collect();
    assert_eq!(ours.len(), 28);
    let lifecycles = |wanted: &str| ours.iter().filter(|row| row["lifecycle"] == wanted).count();
    assert_eq!(
        (lifecycles("current"), lifecycles("superseded"), lifecycles("retracted")),
        (10, 16, 2)
    );
    for lifecycle in ["current", "history", "all"] {
        for (from, to) in [
            (None, None),
            (Some("2024-01-03"), Some("2024-01-05")),
            (Some("2024-01-09"), None),
        ] {
            let mut args = json!({"profile": "alex", "kind": "medication", "lifecycle": lifecycle, "limit": 2});
            if let Some(from) = from {
                args["from"] = json!(from);
            }
            if let Some(to) = to {
                args["to"] = json!(to);
            }
            let paged = every_page(&mcp, args).await?;
            let expected: Vec<Value> = all
                .iter()
                .filter(|row| lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current"))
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
