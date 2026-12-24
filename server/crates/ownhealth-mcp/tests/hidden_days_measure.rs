//! Scratch measurement for #616, no assertion on the product: what each reader gets before and after an
//! Apple Health import adds newer days, when that import is hidden from agents. A line that moves tells
//! something of a hidden day.

mod common;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

fn day(ago: i64) -> NaiveDate {
    static REFERENCE: std::sync::OnceLock<NaiveDate> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| Utc::now().date_naive()) - Duration::days(ago)
}

fn noon(ago: i64) -> anyhow::Result<DateTime<Utc>> {
    day(ago)
        .and_hms_opt(12, 0, 0)
        .map(|t| t.and_utc())
        .ok_or_else(|| anyhow::anyhow!("bad time"))
}

/// An import with one sample a day of every metric the rules and the calculators read.
async fn import(w: &World, src: &str, age_min: i32, ago: &[i64], values: &[(&str, f32)]) -> R {
    let pid = w.pid("alex");
    // a stored file, so the ZIP can carry it
    let sha = w.rt.blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, src.as_bytes())?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes) \
         values ($1, $2, decode($3, 'hex'), 'application/zip', 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(pid)
    .bind(&sha)
    .fetch_one(&w.db.pool)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, import_ref, label, actor_kind, created_at) \
         values ($1, $2, 'apple_health', $3, 'export.xml', 'Apple Health export', 'system', \
         now() - make_interval(mins => $4))",
    )
    .bind(src)
    .bind(pid)
    .bind(doc)
    .bind(age_min)
    .execute(&w.db.pool)
    .await?;
    let sid: i16 = sqlx::query_scalar(
        "with s as (insert into wearable_source (profile_id, provider, device) values ($1, 'apple_health', \
         'Apple Watch') on conflict do nothing returning id) select id from s union all \
         select id from wearable_source where profile_id = $1 and provider = 'apple_health' limit 1",
    )
    .bind(pid)
    .fetch_one(&w.db.pool)
    .await?;
    for d in ago {
        for (metric, v) in values {
            sqlx::query(
                "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
                 values ($1, $2, $3, $4, $5, 0, $6, $7)",
            )
            .bind(pid)
            .bind(metric)
            .bind(noon(*d)?)
            .bind((*metric == "sleep_asleep").then_some(noon(*d)? + Duration::hours(1)))
            .bind(v)
            .bind(sid)
            .bind(doc)
            .execute(&w.db.pool)
            .await?;
        }
    }
    let mut c = w.conn().await?;
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut c, pid, None, None).await?;
    Ok(())
}

/// The lab values and the smoking status SCORE2 and PREVENT need, with no office blood pressure.
async fn risk_inputs(w: &World) -> R {
    w.exec("update profile set country = 'ES'").await?;
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    let on = day(60).to_string();
    for (name, group, value) in [
        ("Total cholesterol", "total_cholesterol", "212"),
        ("HDL-C", "hdl_c", "52"),
    ] {
        let o = obs(name, value, Some("mg/dL"), group, None, &on).printed("report_key", json!("synthetic-lipids"));
        add_obs(&mut c, pid, o, None).await?;
    }
    let o = obs("Smoking status", "Never smoked", None, "smoking_status", None, &on)
        .category("survey")
        .text("Never smoked")
        .printed("value_code", json!("266919005"));
    add_obs(&mut c, pid, o, None).await?;
    Ok(())
}

type Views = Vec<(&'static str, Value)>;

/// Every answer that comes from the rules result, or from a calculator that reads wearable days.
async fn views(w: &World) -> anyhow::Result<Views> {
    let pid = w.pid("alex");
    let mut out: Views = Vec::new();
    let token = w.tok().await?;
    let c = w.connect_real(&token).await?;
    out.push((
        "agent get_health_status",
        c.call("get_health_status", json!({"profile": "alex"})).await?.ok(),
    ));
    out.push((
        "agent status.md",
        json!(c.read_text("ownhealth://profile/alex/status.md").await?),
    ));
    for (name, uri) in [
        ("agent status resource", "ownhealth://profile/alex/status"),
        ("agent calculators resource", "ownhealth://profile/alex/calculators"),
        ("agent profiles resource", "ownhealth://profiles"),
    ] {
        out.push((name, serde_json::from_str(&c.read_text(uri).await?)?));
    }
    let scopes = all();
    let mut c = w.conn().await?;
    let body = ownhealth_rules::build_state(&mut c, pid, day(0), None).await?;
    out.push(("rules flags (alerts)", body["flags"].clone()));
    out.push(("rules stale", body["stale"].clone()));
    out.push(("rules never_measured", body["never_measured"].clone()));
    out.push(("rules result, whole", body));
    out.push((
        "web glance page",
        ownhealth_rules::dashboard(&mut c, pid, day(0), "en", &scopes).await?,
    ));
    let due = ownhealth_rules::prevention::build_document(&mut c, pid, day(0)).await?;
    out.push(("due items", due["items"].clone()));
    out.push(("due document, whole", due));
    out.push((
        "next draw",
        ownhealth_rules::next_draw::build_for(&mut c, pid, day(0), &scopes).await?,
    ));
    for (name, specialty) in [
        ("summary gp", "gp"),
        ("summary cardiology", "cardiology"),
        ("summary ips", "ips"),
    ] {
        let opts = ownhealth_rules::summary::Options {
            lang: "en".into(),
            specialty: specialty.into(),
            sensitive_open: false,
            as_of: day(0),
        };
        out.push((
            name,
            ownhealth_rules::summary::build(&mut c, pid, &scopes, &opts).await?,
        ));
    }
    out.push((
        "ips bundle",
        ownhealth_ops::ips::build(&mut c, pid, &scopes, "en", day(0))
            .await?
            .bundle,
    ));
    let zip = std::io::Cursor::new(Vec::new());
    // the made-up imports have no stored file, so an export that needs one says so instead of ending the run
    let manifest = match ownhealth_ops::export::export_profile(&mut c, &w.rt.blobs, pid, zip, "zip").await {
        Ok(manifest) => manifest,
        Err(e) => json!({"files": [{"path": "error", "lines": e.to_string()}]}),
    };
    let files: serde_json::Map<String, Value> = manifest["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| (f["path"].as_str().unwrap_or_default().to_string(), f["lines"].clone()))
        .collect();
    out.push(("zip, lines per file", Value::Object(files)));
    Ok(out)
}

fn moved(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys: std::collections::BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for k in keys {
                moved(
                    &format!("{path}.{k}"),
                    x.get(k).unwrap_or(&Value::Null),
                    y.get(k).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                moved(&format!("{path}[{i}]"), p, q, out);
            }
        }
        _ if a != b => {
            let short = |v: &Value| v.to_string().chars().take(260).collect::<String>();
            out.push(format!("{path}: {} -> {}", short(a), short(b)));
        }
        _ => {}
    }
}

/// Print what moved in each view; what also moves with no change at all is noise and says so.
fn report(title: &str, noise: &Views, before: &Views, after: &Views) {
    println!("MEASURE ==== {title}");
    for (((name, n), (_, b)), (_, a)) in noise.iter().zip(before).zip(after) {
        let (mut quiet, mut lines) = (Vec::new(), Vec::new());
        moved("", n, b, &mut quiet);
        moved("", b, a, &mut lines);
        let noisy: std::collections::BTreeSet<&str> = quiet.iter().filter_map(|l| l.split(": ").next()).collect();
        lines.retain(|l| l.split(": ").next().is_none_or(|p| !noisy.contains(p)));
        println!("MEASURE {name}: {} moved, {} noise", lines.len(), noisy.len());
        for l in lines {
            println!("MEASURE     {l}");
        }
    }
}

const OLD: [(&str, f32); 6] = [
    ("hr_resting", 55.0),
    ("steps", 8000.0),
    ("vo2max", 40.0),
    ("sleep_asleep", 420.0),
    ("hrv_rmssd", 45.0),
    ("bp_systolic", 118.0),
];
const NEW: [(&str, f32); 6] = [
    ("hr_resting", 75.0),
    ("steps", 2000.0),
    ("vo2max", 30.0),
    ("sleep_asleep", 300.0),
    ("hrv_rmssd", 20.0),
    ("bp_systolic", 158.0),
];

async fn measure(title: &str, older_days: bool) -> R {
    let w = world().await?;
    risk_inputs(&w).await?;
    if older_days {
        import(&w, "src_measure_older", 60, &[10, 11, 12], &OLD).await?;
    }
    let noise = views(&w).await?;
    let before = views(&w).await?;
    import(&w, "src_measure_newest", 1, &[1, 2, 3], &NEW).await?;
    w.exec("update src set document_detached = true where id = 'src_measure_newest'")
        .await?;
    let after = views(&w).await?;
    // the days are hidden from an agent: the wearables tool does not show them
    let token = w.tok().await?;
    let c = w.connect_real(&token).await?;
    let args = json!({"profile": "alex", "view": "series", "metric": "steps", "from": day(5).to_string(), "to": day(0).to_string()});
    let steps = c.call("get_wearables", args).await?;
    assert!(
        !steps.text.contains(&day(1).to_string()) || steps.sc["data"]["items"] == json!([]),
        "{}",
        steps.sc
    );
    report(title, &noise, &before, &after);
    // the control: the same days did reach the web page, so a view that did not move does not read them
    assert_ne!(before[9].1, after[9].1, "the glance page reads the days");
    Ok(())
}

#[tokio::test]
async fn measure_newer_hidden_days_after_visible_ones() -> R {
    measure("older visible days, then three newer hidden days", true).await
}

#[tokio::test]
async fn measure_hidden_days_only() -> R {
    measure("no visible day, then three hidden days", false).await
}
