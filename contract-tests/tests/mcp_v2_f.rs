//! Lane F's v2 reads through both HTTP protocol versions: the timeline and the wearable rollups.

use anyhow::Context;
use ownhealth_contract_tests::shape::assert_shape;
use ownhealth_contract_tests::{Client, Mcp, assert_envelope, strings};
use serde_json::json;

/// The demo household's wearable window ends on its fixed as_of day (2026-11-07).
const FROM: &str = "2026-08-10";
const TO: &str = "2026-11-07";

const KINDS: [&str; 9] = [
    "condition",
    "document",
    "imaging",
    "immunization",
    "lab",
    "medication",
    "procedure",
    "symptom_episode",
    "visit",
];

fn events(env: &serde_json::Value) -> anyhow::Result<&Vec<serde_json::Value>> {
    env["data"]["events"].as_array().context("events")
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_timeline_projects_the_record_with_sources_and_pages() -> anyhow::Result<()> {
    let c = Client::new()?;
    let (_, plain) = c
        .token(
            json!({"scopes": ["read:labs", "read:records"], "profiles": ["alex"], "lang": "en",
                   "identity_mode": "full"}),
        )
        .await?;
    for modern in [false, true] {
        let mcp = Mcp::new(&plain)?;
        let mcp = if modern { mcp.modern() } else { mcp };
        let reply = mcp
            .call("get_timeline", json!({"profile": "alex", "limit": 100}))
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_timeline", &reply.sc)?;

        let rows = events(&reply.sc)?;
        assert!(!rows.is_empty());
        let mut last: Option<(&str, &str)> = None;
        let mut lab = 0;
        let mut wrapped = 0;
        for row in rows {
            let kind = row["kind"].as_str().context("kind")?;
            assert!(KINDS.contains(&kind), "{kind}");
            let date = row["date"].as_str().context("date")?;
            let id = row["id"].as_str().context("id")?;
            if let Some((last_date, last_id)) = last {
                assert!(
                    date < last_date || (date == last_date && id > last_id),
                    "newest first, id breaks ties: {row}"
                );
            }
            last = Some((date, id));
            lab += usize::from(kind == "lab");
            if row["label"]["trust"] == "untrusted_text" {
                wrapped += 1;
            }
        }
        assert!(lab > 0, "the demo labs are on the timeline: {rows:?}");
        assert!(wrapped > 0, "record text is wrapped: {rows:?}");

        // a cited source resolves for this token
        let src = rows
            .iter()
            .find_map(|row| row["src"].as_str())
            .context("an event with a source")?;
        let resolved = mcp.ok("get_source", json!({"src_id": src})).await?;
        assert_eq!(resolved["data"]["src_id"], src);

        // a day filter keeps only that day
        let day = rows[0]["date"].as_str().context("date")?;
        let same_day: Vec<&str> = rows
            .iter()
            .filter(|row| row["date"] == day)
            .filter_map(|row| row["id"].as_str())
            .collect();
        let filtered = mcp
            .ok(
                "get_timeline",
                json!({"profile": "alex", "from": day, "to": day, "limit": 100}),
            )
            .await?;
        let got: Vec<&str> = events(&filtered)?
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert!(!got.is_empty());
        assert!(events(&filtered)?.iter().all(|row| row["date"] == day));
        if reply.sc["budget"]["truncated"] == false {
            assert_eq!(got, same_day);
        }

        let symptoms = mcp
            .ok(
                "get_timeline",
                json!({"profile": "alex", "kinds": ["symptom_episode"]}),
            )
            .await?;
        assert!(
            events(&symptoms)?
                .iter()
                .all(|row| row["kind"] == "symptom_episode")
        );

        // one kind only
        let labs = mcp
            .ok(
                "get_timeline",
                json!({"profile": "alex", "kinds": ["lab"], "limit": 100}),
            )
            .await?;
        assert!(!events(&labs)?.is_empty());
        assert!(events(&labs)?.iter().all(|row| row["kind"] == "lab"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_timeline_domain_only_withholds_the_rest() -> anyhow::Result<()> {
    let c = Client::new()?;
    let labs = c.mcp(&["read:labs"], &["alex"]).await?.modern();
    let reply = labs
        .call("get_timeline", json!({"profile": "alex"}))
        .await?;
    assert!(!reply.is_error, "{}", reply.sc);
    assert_envelope(&reply.sc)?;
    assert_shape("mcp_v2_timeline_domain_only", &reply.sc)?;
    let rows = events(&reply.sc)?;
    assert!(rows.iter().any(|row| row["kind"] == "lab"), "{rows:?}");
    // the lab report files a lab reader may open come with the labs
    assert!(
        rows.iter().all(|row| row["kind"] == "lab"
            || (row["kind"] == "document" && row["label"] == "Archivo de analítica")),
        "{rows:?}"
    );
    assert_eq!(strings(&reply.sc["withheld"]["by_scope"]), vec!["records"]);

    // a scope with no timeline kind of its own sees an empty timeline, and why
    let wear = c.mcp(&["read:wearables"], &["alex"]).await?.modern();
    let reply = wear
        .call("get_timeline", json!({"profile": "alex"}))
        .await?;
    assert!(!reply.is_error, "{}", reply.sc);
    assert!(events(&reply.sc)?.is_empty());
    assert_eq!(
        strings(&reply.sc["withheld"]["by_scope"]),
        vec!["labs", "records"]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_timeline_validates_inputs_and_binds_cursors() -> anyhow::Result<()> {
    let c = Client::new()?;
    let mcp = c
        .mcp(&["read:labs", "read:records"], &["alex"])
        .await?
        .modern();
    let page = mcp
        .ok("get_timeline", json!({"profile": "alex", "limit": 1}))
        .await?;
    assert_eq!(events(&page)?.len(), 1);
    let cursor = page["next_cursor"].as_str().context("next cursor")?;
    let args = json!({"profile": "alex", "limit": 1, "cursor": cursor});
    let next = mcp.ok("get_timeline", args.clone()).await?;
    assert_eq!(events(&next)?.len(), 1);
    assert_ne!(events(&next)?[0]["id"], events(&page)?[0]["id"]);
    let other = c
        .mcp(&["read:labs", "read:records"], &["alex"])
        .await?
        .modern();
    assert_eq!(
        other.call("get_timeline", args).await?.code(),
        Some("bad_input")
    );

    for bad in [
        json!({"profile": "alex", "from": "2026-11-07", "to": "2026-08-10"}),
        json!({"profile": "alex", "kinds": ["note"]}),
        json!({"profile": "alex", "kinds": "lab"}),
        json!({"profile": "alex", "cursor": "CANARY-491"}),
        json!({"profile": "alex", "surprise": 1}),
    ] {
        let reply = mcp.call("get_timeline", bad).await?;
        assert_eq!(reply.code(), Some("bad_input"));
        assert!(!reply.sc.to_string().contains("CANARY-491"));
    }
    let denied = c.mcp(&["read:summary"], &["alex"]).await?;
    assert!(
        !denied
            .tool_names()
            .await?
            .iter()
            .any(|n| n == "get_timeline")
    );
    assert_eq!(
        denied
            .call("get_timeline", json!({"profile": "alex"}))
            .await?
            .code(),
        Some("scope_missing")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_wearables_summary_and_series_follow_the_rollups() -> anyhow::Result<()> {
    let c = Client::new()?;
    let (_, plain) = c
        .token(
            json!({"scopes": ["read:wearables"], "profiles": ["alex"], "lang": "en", "identity_mode": "full"}),
        )
        .await?;
    for modern in [false, true] {
        let mcp = Mcp::new(&plain)?;
        let mcp = if modern { mcp.modern() } else { mcp };
        let reply = mcp
            .call(
                "get_wearables",
                json!({"profile": "alex", "from": FROM, "to": TO}),
            )
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_wearables_summary", &reply.sc)?;
        assert_eq!(reply.sc["data"]["view"], "summary");
        let items = reply.sc["data"]["items"].as_array().context("items")?;
        assert!(!items.is_empty());
        assert!(reply.sc["withheld"].get("vendor_terms").is_none());
        let mut last: Option<(&str, &str)> = None;
        for item in items {
            let date = item["date"].as_str().context("date")?;
            let metric = item["metric"].as_str().context("metric")?;
            assert!(item["value"].is_number(), "{item}");
            if let Some((last_date, last_metric)) = last {
                assert!(
                    date < last_date || (date == last_date && metric > last_metric),
                    "newest first, metric breaks ties: {item}"
                );
            }
            last = Some((date, metric));
        }

        // the same rollups as the app's Wearables page
        let rest = c
            .get(&format!("/api/profiles/alex/wearables/summary?as_of={TO}"))
            .await?
            .expect(200)?;
        for entry in rest.json["metrics"].as_array().context("rest metrics")? {
            let metric = entry["metric"].as_str().context("metric")?;
            let mine = items
                .iter()
                .find(|item| item["metric"] == metric)
                .with_context(|| format!("{metric} in the MCP summary"))?;
            assert_eq!(mine["value"], entry["latest"], "{metric}");
            assert_eq!(mine["date"], entry["latest_date"], "{metric}");
        }

        // one metric's daily series
        let metric = items[0]["metric"].as_str().context("metric")?;
        let series = mcp
            .ok(
                "get_wearables",
                json!({"profile": "alex", "view": "series", "metric": metric, "from": FROM, "to": TO}),
            )
            .await?;
        assert_shape("mcp_v2_wearables_series", &series)?;
        assert_eq!(series["data"]["view"], "series");
        assert_eq!(series["data"]["metric"], metric);
        let points = series["data"]["items"].as_array().context("items")?;
        assert!(!points.is_empty());
        let mut last_date: Option<&str> = None;
        for point in points {
            assert_eq!(point["metric"], metric);
            let date = point["date"].as_str().context("date")?;
            assert!((FROM..=TO).contains(&date), "{date}");
            if let Some(last) = last_date {
                assert!(date < last, "newest first: {point}");
            }
            last_date = Some(date);
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_wearables_validates_metric_window_and_scope() -> anyhow::Result<()> {
    let c = Client::new()?;
    let mcp = c.mcp(&["read:wearables"], &["alex"]).await?.modern();
    for bad in [
        json!({"profile": "alex", "view": "series", "from": FROM, "to": TO}),
        json!({"profile": "alex", "view": "series", "metric": "no_such_metric", "from": FROM, "to": TO}),
        json!({"profile": "alex", "metric": "no_such_metric", "from": FROM, "to": TO}),
        json!({"profile": "alex", "from": TO, "to": FROM}),
        json!({"profile": "alex", "to": TO}),
        json!({"profile": "alex", "from": FROM, "to": TO, "resolution": "hour"}),
        json!({"profile": "alex", "from": FROM, "to": TO, "resolution": "week"}),
        json!({"profile": "alex", "from": FROM, "to": TO, "view": "raw"}),
    ] {
        let reply = mcp.call("get_wearables", bad.clone()).await?;
        assert_eq!(reply.code(), Some("bad_input"), "{bad}");
    }
    // a registered metric with no data in the window is an empty series, not an error
    let empty = mcp
        .ok(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "vo2max", "from": "2020-01-01", "to": "2020-01-31"}),
        )
        .await?;
    assert!(empty["data"]["items"].as_array().is_some_and(Vec::is_empty));

    let denied = c.mcp(&["read:labs"], &["alex"]).await?;
    assert!(
        !denied
            .tool_names()
            .await?
            .iter()
            .any(|n| n == "get_wearables")
    );
    assert_eq!(
        denied
            .call(
                "get_wearables",
                json!({"profile": "alex", "from": FROM, "to": TO})
            )
            .await?
            .code(),
        Some("scope_missing")
    );
    Ok(())
}
