//! REST: `GET /api/profiles/{p}/next-draw` and `GET .../next-draw.pdf`, the next-draw planner in one
//! language and as a printable request. Alex calls over HTTP through dev auth; Sam (a viewer of Alex,
//! read:summary only) is refused.

#[path = "../../ownhealth-rules/tests/common/mod.rs"]
mod common;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use ownhealth_api::routes::next_draw;
use ownhealth_core::Runtime;
use ownhealth_core::access::Principal;
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn env() -> anyhow::Result<(common::Seeded, tempfile::TempDir, Runtime, Router)> {
    common::install_fake_genome();
    let s = common::seeded().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = s.db.settings(dir.path())?;
    settings.dev_auth = true;
    let rt = Runtime::with_pool(settings, s.pool().clone())?;
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    Ok((s, dir, rt, app))
}

async fn call(app: &Router, uri: &str) -> anyhow::Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
    let res = app.clone().oneshot(Request::get(uri).body(Body::empty())?).await?;
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = to_bytes(res.into_body(), usize::MAX).await?;
    Ok((status, headers, bytes.to_vec()))
}

async fn json(app: &Router, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let (st, _, bytes) = call(app, uri).await?;
    Ok((st, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

#[tokio::test]
async fn the_owner_reads_the_plan_in_both_languages_and_prints_it() -> R {
    let (s, _dir, _rt, app) = env().await?;
    let (st, en) = json(&app, "/api/profiles/alex/next-draw?as_of=2026-11-07&lang=en").await?;
    assert_eq!(st, StatusCode::OK, "{en}");
    let (_, es) = json(&app, "/api/profiles/alex/next-draw?as_of=2026-11-07&lang=es").await?;
    assert_eq!(en["state_hash"], es["state_hash"]);
    assert_eq!(en["count"], 6);
    assert_eq!(en["sections"][1]["title"], "Biotin");
    assert_eq!(es["sections"][1]["title"], "Biotina");
    assert_eq!(es["sections"][1]["items"][1]["name"], "TSH");
    assert_eq!(es["labels"]["title"], "Pruebas para la próxima analítica");

    let (st, h, pdf) = call(
        &app,
        "/api/profiles/alex/next-draw.pdf?as_of=2026-11-07&lang=es&hide_name=1",
    )
    .await?;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert!(pdf.starts_with(b"%PDF-"));
    let disp = h[header::CONTENT_DISPOSITION].to_str()?;
    assert_eq!(
        disp,
        "inline; filename=\"ownhealth-next-draw-unnamed-es-2026-11-07.pdf\""
    );
    let (_, again, pdf2) = call(
        &app,
        "/api/profiles/alex/next-draw.pdf?as_of=2026-11-07&lang=es&hide_name=1",
    )
    .await?;
    assert_eq!(pdf, pdf2, "the same plan prints the same bytes");
    assert_eq!(again[header::CACHE_CONTROL], "no-store");
    let (_, named, _) = call(&app, "/api/profiles/alex/next-draw.pdf?as_of=2026-11-07&lang=en").await?;
    assert!(
        named[header::CONTENT_DISPOSITION]
            .to_str()?
            .contains("ownhealth-next-draw-alex-en-")
    );

    let rows: Vec<(String, Option<Vec<String>>, Option<String>)> = sqlx::query_as(
        "select via, src_ids, args_summary from audit_event where resource_type = 'next_draw' order by id",
    )
    .fetch_all(s.pool())
    .await?;
    assert_eq!(rows.len(), 5, "{rows:?}");
    let (via, srcs, args) = &rows[2];
    assert_eq!(via, "export");
    assert!(
        srcs.as_ref().is_some_and(|s| s.contains(&"src_a05".to_string())),
        "{srcs:?}"
    );
    assert_eq!(args.as_deref(), Some("lang=es;hide_name=1;pages=1"));

    let (bad, _) = json(&app, "/api/profiles/alex/next-draw.pdf?hide_name=maybe").await?;
    assert_eq!(bad, StatusCode::UNPROCESSABLE_ENTITY);
    let (bad, _) = json(&app, "/api/profiles/alex/next-draw?as_of=yesterday").await?;
    assert_eq!(bad, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[tokio::test]
async fn a_viewer_without_read_labs_is_refused() -> R {
    let (s, _dir, rt, _app) = env().await?;
    let user = s.user("sam");
    let household: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(user)
        .fetch_one(s.pool())
        .await?;
    let sam = Principal::session(user, household);
    let refused = next_draw::plan(&rt, &sam, "alex", None, None).await;
    let res = axum::response::IntoResponse::into_response(refused.err().ok_or_else(|| anyhow::anyhow!("allowed"))?);
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    Ok(())
}

/// A lab gap is a prevention item, and every prevention item is a record: a caller who cannot read
/// Carmen's records (here her lock on read:records binds Alex, her caregiver) gets only the values
/// outside the lab range, as the Due list beside it shows no gap.
#[tokio::test]
async fn a_caregiver_without_read_records_sees_only_the_lab_range_lines() -> R {
    let (s, _dir, _rt, app) = env().await?;
    let groups = |plan: &Value| -> Vec<(String, String)> {
        plan["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["items"].as_array().into_iter().flatten())
            .flat_map(|it| {
                it["reasons"].as_array().into_iter().flatten().map(move |r| {
                    (
                        it["group"].as_str().unwrap_or_default().to_string(),
                        r["kind"].as_str().unwrap_or_default().to_string(),
                    )
                })
            })
            .collect()
    };
    let (st, open) = json(&app, "/api/profiles/carmen/next-draw?as_of=2026-11-07&lang=en").await?;
    assert_eq!(st, StatusCode::OK, "{open}");
    assert!(groups(&open).iter().any(|(_, k)| k == "never_measured"), "{open:#}");
    sqlx::query("update profile set locks = array['read:records'] where id = $1")
        .bind(s.pid("carmen"))
        .execute(s.pool())
        .await?;
    let (st, locked) = json(&app, "/api/profiles/carmen/next-draw?as_of=2026-11-07&lang=en").await?;
    assert_eq!(st, StatusCode::OK, "{locked}");
    assert!(locked["prevention_hash"].is_null(), "{locked}");
    let got = groups(&locked);
    assert!(!got.is_empty() && got.iter().all(|(_, k)| k == "lab_range"), "{got:?}");
    assert_eq!(locked["count"], got.len(), "{locked:#}");
    Ok(())
}

/// A `lang` the registry does not hold is refused on the plan and the sheet; an empty one counts as
/// absent, and an absent one reads the caller's language (Alex's is Spanish).
#[tokio::test]
async fn a_lang_outside_the_registry_is_refused_and_an_empty_one_reads_the_default() -> R {
    let (_s, _dir, _rt, app) = env().await?;
    for route in ["next-draw", "next-draw.pdf"] {
        for bad in ["xx", "en-US"] {
            let (st, body) = json(&app, &format!("/api/profiles/alex/{route}?as_of=2026-11-07&lang={bad}")).await?;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{route} {bad}: {body}");
            assert_eq!(body["detail"][0]["type"], "literal_error", "{body}");
            assert_eq!(body["detail"][0]["loc"], serde_json::json!(["query", "lang"]), "{body}");
        }
    }
    for tail in ["", "&lang="] {
        let (st, plan) = json(&app, &format!("/api/profiles/alex/next-draw?as_of=2026-11-07{tail}")).await?;
        assert_eq!(st, StatusCode::OK, "{tail}: {plan}");
        assert_eq!(plan["labels"]["title"], "Pruebas para la próxima analítica", "{tail}");
        let (st, _, pdf) = call(
            &app,
            &format!("/api/profiles/alex/next-draw.pdf?as_of=2026-11-07{tail}"),
        )
        .await?;
        assert_eq!(st, StatusCode::OK, "{tail}");
        assert!(pdf.starts_with(b"%PDF"), "{tail}");
    }
    Ok(())
}
