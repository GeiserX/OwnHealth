//! Lane A routes (tests/normalize/test_norm_api.py): observations, trend, aliases. Each test runs
//! the router on its own throwaway database (scripts/test-db.sh) as a browser session.

use axum::Router;
use axum::body::Body;
use chrono::{TimeZone, Utc};
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::observations::{CommitOptions, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::TestDb;
use ownhealth_normalize::{RowIn, normalize_row};
use serde_json::{Value, json};
use sqlx::PgConnection;
use tower::ServiceExt;

type R = anyhow::Result<()>;

const ROWS: [(&str, &str, &str, &str, &str); 4] = [
    ("2024-03-02", "Colesterol LDL", "118", "mg/dL", "< 130"),
    ("2025-01-20", "Colesterol LDL directo", "84", "mg/dL", "< 130"),
    ("2026-09-14", "Colesterol LDL", "3,4", "mmol/L", "< 3,36"),
    ("2026-09-14", "Ferritina", "120", "ng/mL", "30 - 400"),
];

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

async fn app() -> anyhow::Result<App> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

async fn row(c: &mut PgConnection, f: &Family, day: &str, name: &str, value: &str, unit: &str, rng: &str) -> R {
    let mut parts = day.split('-').map(|x| x.parse::<u32>().unwrap_or(1));
    let (y, m, d) = (
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(1),
    );
    let when = Utc
        .with_ymd_and_hms(y as i32, m, d, 8, 0, 0)
        .single()
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    let n = normalize_row(
        c,
        &RowIn {
            profile_id: f.profile("alex"),
            printed_name: name,
            printed_value: value,
            printed_unit: Some(unit),
            printed_range: Some(rng),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(when.fixed_offset()),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    let mut src = SrcIn::manual(None);
    src.label = Some(format!("LabNorte {day}"));
    commit_observation(c, &n.observation, &SrcRef::New(src), CommitOptions::new("person")).await?;
    Ok(())
}

async fn seed(a: &App) -> R {
    let mut tx = a.rt.pool.begin().await?;
    for (day, name, value, unit, rng) in ROWS {
        row(&mut tx, &a.family, day, name, value, unit, rng).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A browser session for one of the family's users.
async fn cookie(a: &App, who: &str) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    Ok(format!("{COOKIE}={secret}"))
}

fn api(a: &App) -> Router {
    ownhealth_api::router().with_state(a.rt.clone())
}

async fn send(a: &App, req: Request<Body>) -> anyhow::Result<(StatusCode, Value)> {
    let res = api(a).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

async fn get(a: &App, who: &str, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::get(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .body(Body::empty())?;
    send(a, req).await
}

async fn post(a: &App, who: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::post(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))?;
    send(a, req).await
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[tokio::test]
async fn test_observations_as_reported_and_converted() -> R {
    let a = app().await?;
    seed(&a).await?;
    let (s, body) = get(&a, "alex", "/profiles/alex/observations?alias_group=ldl_c").await?;
    assert_eq!(s, StatusCode::OK, "{body}");
    let items = body["items"].as_array().cloned().unwrap_or_default();
    let got: Vec<Value> = items
        .iter()
        .map(|i| json!([i["date"], i["value"], i["unit"]]))
        .collect();
    assert_eq!(
        got,
        vec![
            json!(["2026-09-14", 3.4, "mmol/L"]),
            json!(["2025-01-20", 84.0, "mg/dL"]),
            json!(["2024-03-02", 118.0, "mg/dL"]),
        ]
    );
    assert_eq!(items[0]["printed"]["value"], "3,4");
    assert_eq!(items[0]["src_label"], "LabNorte 2026-09-14");
    assert_eq!(items[0]["interpretation"], "H");
    assert_eq!(items[0]["name"], "Colesterol LDL");
    let (_, conv) = get(
        &a,
        "alex",
        "/profiles/alex/observations?alias_group=ldl_c&units=conventional",
    )
    .await?;
    assert_eq!(round1(conv["items"][0]["value"].as_f64().unwrap_or_default()), 131.5);
    let (_, si) = get(&a, "alex", "/profiles/alex/observations?q=LDL%20cholesterol&units=si").await?;
    let si = si["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(si.len(), 3);
    assert!(si.iter().all(|i| i["unit"] == "mmol/L"), "{si:?}");
    let n: i64 =
        sqlx::query_scalar("select count(*) from audit_event where resource_type = 'observation' and profile_id = $1")
            .bind(a.family.profile("alex"))
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(n, 3);
    Ok(())
}

#[tokio::test]
async fn test_trend() -> R {
    let a = app().await?;
    seed(&a).await?;
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=LOINC:13457-7&window=P5Y&lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert!(t["alias_group"] == "ldl_c" && t["unit"] == "mg/dL", "{t}");
    let points = t["points"].as_array().cloned().unwrap_or_default();
    let values: Vec<f64> = points.iter().filter_map(|p| p["value"].as_f64()).collect();
    assert_eq!(&values[..2], &[118.0, 84.0]);
    assert_eq!(round1(values[2]), 131.5);
    assert_eq!(points[2]["printed"], "3,4 mmol/L");
    assert_eq!(t["codes"], json!(["LOINC:13457-7", "LOINC:18262-6", "LOINC:39469-2"]));
    let lim: Vec<String> = t["limitations"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .collect();
    assert!(lim.iter().any(|x| x.contains("Direct assay")), "{lim:?}");
    assert!(lim.iter().any(|x| x.contains("molar mass of cholesterol")), "{lim:?}");
    let (_, es) = get(&a, "alex", "/profiles/alex/trend?code=LOINC:13457-7&window=P5Y&lang=es").await?;
    let es: Vec<String> = es["limitations"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|x| x.as_str().map(String::from))
        .collect();
    assert!(
        es.iter().any(|x| x.contains("masa molar de C27H46O (386,654 g/mol)")),
        "{es:?}"
    );
    assert!(es.iter().any(|x| x.contains("(LOINC 18262-6)")), "{es:?}");
    assert!(!es.iter().any(|x| x.contains("Cholesterol in LDL")), "{es:?}");
    assert!(!es.iter().any(|x| x.contains("are ") || x.contains("Labs ")), "{es:?}");
    let st = &t["stats"];
    let last = values[2];
    let pct = st["last_vs_previous_pct"].as_f64().unwrap_or_default();
    assert_eq!(st["n"], 3);
    assert_eq!(pct, round1((last - 84.0) / 84.0 * 100.0));
    assert_ne!(pct, pct.round()); // one decimal, not a whole number
    let rcv = st["rcv_pct"].as_f64().unwrap_or_default();
    // each point after the first comes from another LOINC code: no change is judged against the RCV
    assert!(
        rcv > 0.0 && st["exceeds_rcv"].is_null() && st["method_change"] == true,
        "{st}"
    );
    let switched: Vec<&Value> = points.iter().map(|p| &p["method_change"]).collect();
    assert_eq!(switched, [&json!(false), &json!(true), &json!(true)]);
    assert!(
        lim.iter()
            .any(|x| x.contains("not compared with the reference change value")),
        "{lim:?}"
    );
    // every CV shown cites the paper it comes from
    assert_eq!((&st["cv_i"], &st["cv_a"]), (&json!("8.46"), &json!("1.77")));
    assert!(
        st["rcv_cite"]
            .as_str()
            .is_some_and(|c| c.starts_with("https://doi.org/")),
        "{st}"
    );
    // no earlier point shares the last one's code, so there is no usual level yet
    assert!(st["baseline"].is_null(), "{st}");
    let statuses: Vec<&Value> = points.iter().map(|p| &p["status"]).collect();
    // lane E's word as of each point's day
    assert!(
        statuses
            .iter()
            .all(|x| ["ok", "watch", "out", "stale", "nodata"].contains(&x.as_str().unwrap_or("?"))),
        "{statuses:?}"
    );
    let (_, one) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=P1Y").await?;
    assert_eq!(one["stats"]["n"], 1);
    let (s, _) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=bad").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = get(&a, "alex", "/profiles/alex/trend?code=zzz%20qqq").await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

/// The biomarker chart's Meds row: a medicine stopped with no stop date is not drawn as running to
/// today; its annotation has no end and says `end_unknown`. One with a stop date carries no such key.
#[tokio::test]
async fn a_medicine_stopped_with_no_end_date_is_not_drawn_to_today() -> R {
    let a = app().await?;
    seed(&a).await?;
    let alex = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    for body in [
        json!({"profile_id": alex, "name": "Ezetimibe", "started": "2024-05-01", "med_status": "stopped"}),
        json!({"profile_id": alex, "name": "Rosuvastatin", "started": "2024-06-01", "stopped": "2025-01-01",
               "med_status": "stopped"}),
    ] {
        let r = ownhealth_core::records::RecordIn::from_json("medication", body)?;
        let src = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(None)
        });
        ownhealth_core::records::add_record(&mut tx, &r, &src, ownhealth_core::records::RecordOptions::new("person"))
            .await?;
    }
    tx.commit().await?;
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=P5Y").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    let marks: Vec<(Value, Value, Option<Value>)> = t["annotations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| ["Ezetimibe", "Rosuvastatin"].contains(&m["label"].as_str().unwrap_or_default()))
        .map(|m| (m["label"].clone(), m["end"].clone(), m.get("end_unknown").cloned()))
        .collect();
    assert_eq!(
        marks,
        [
            (json!("Ezetimibe"), Value::Null, Some(json!(true))),
            (json!("Rosuvastatin"), json!("2025-01-01"), None),
        ]
    );
    Ok(())
}

/// One LDL printed by a lab, on a document named after that lab.
async fn lab_row(c: &mut PgConnection, f: &Family, lab: &str, day: &str, value: &str) -> R {
    lab_row_in(c, f, lab, day, value, Some("mg/dL")).await
}

async fn lab_row_in(c: &mut PgConnection, f: &Family, lab: &str, day: &str, value: &str, unit: Option<&str>) -> R {
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', $4) returning id",
    )
    .bind(f.household_id)
    .bind(f.profile("alex"))
    .bind(format!("{lab} {day} {value}").into_bytes())
    .bind(lab)
    .fetch_one(&mut *c)
    .await?;
    let when = Utc.from_utc_datetime(
        &chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")?
            .and_hms_opt(8, 0, 0)
            .unwrap_or_default(),
    );
    let n = normalize_row(
        c,
        &RowIn {
            profile_id: f.profile("alex"),
            printed_name: "Colesterol LDL",
            printed_value: value,
            printed_unit: unit,
            printed_range: Some("< 130"),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(when.fixed_offset()),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = n.observation;
    obs.document_id = Some(doc); // the caller links the document, as the PDF import does
    commit_observation(c, &obs, &SrcRef::New(SrcIn::manual(None)), CommitOptions::new("person")).await?;
    Ok(())
}

/// The lab name comes from the report, so a reader without read:labs never sees it, even on a row of
/// another category that stays linked to that report (a lab result corrected into a vital sign).
#[tokio::test]
async fn a_reader_without_lab_access_sees_no_lab_name() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let mut group = String::new();
    for (lab, day, v) in [("LabNorte", 10, "62"), ("LabSur", 11, "64")] {
        let doc: uuid::Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name) \
             values ($1, $2, $3, 'application/pdf', 1, 'lab_report', $4) returning id",
        )
        .bind(a.family.household_id)
        .bind(a.family.profile("alex"))
        .bind(format!("synthetic lab report {lab}").into_bytes())
        .bind(lab)
        .fetch_one(&mut *tx)
        .await?;
        let n = normalize_row(
            &mut tx,
            &RowIn {
                profile_id: a.family.profile("alex"),
                printed_name: "Frecuencia cardiaca",
                printed_value: v,
                printed_unit: Some("/min"),
                printed_range: None,
                printed_flag: None,
                timing: ownhealth_core::observations::EffectiveTiming::exact(
                    Utc.with_ymd_and_hms(2026, 3, day, 8, 0, 0)
                        .single()
                        .ok_or_else(|| anyhow::anyhow!("date"))?
                        .fixed_offset(),
                ),
                lang: "es",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: Some(doc),
            },
        )
        .await?;
        let mut obs = n.observation;
        obs.category = "vital-signs".into();
        obs.document_id = Some(doc);
        group = obs.alias_group.clone();
        commit_observation(
            &mut tx,
            &obs,
            &SrcRef::New(SrcIn::manual(None)),
            CommitOptions::new("person"),
        )
        .await?;
    }
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(vec!["read:vitals".to_string()])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let uri = "/profiles/alex/observations?category=vital-signs";
    let (s, own) = get(&a, "alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{own}");
    assert!(own.to_string().contains("LabNorte"), "{own}");
    let (s, other) = get(&a, "sam", uri).await?;
    assert_eq!(s, StatusCode::OK, "{other}");
    let items = other["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 2, "{other}");
    assert!(items.iter().all(|i| i["lab"].is_null()), "{other}");
    assert!(!other.to_string().contains("LabNorte"), "{other}");
    // the trend hides the names too, but still marks the switch from one lab to the other
    let uri = format!("/profiles/alex/trend?code={group}&window=P5Y");
    let (s, own) = get(&a, "alex", &uri).await?;
    assert_eq!(s, StatusCode::OK, "{own}");
    assert_eq!(own["points"][1]["lab"], json!("LabSur"), "{own}");
    let (s, other) = get(&a, "sam", &uri).await?;
    assert_eq!(s, StatusCode::OK, "{other}");
    let points = other["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{other}");
    assert!(points.iter().all(|p| p["lab"].is_null()), "{other}");
    assert_eq!(points[1]["method_change"], json!(true), "{other}");
    assert!(!other.to_string().contains("LabNorte"), "{other}");
    Ok(())
}

/// The lab that issued a report reaches only a reader who may open the report, on every HTTP path:
/// the row's lab, its source label, its alias group, the trend and the source itself. A vital sign
/// read from a LabNorte report is the case: a read:vitals reader sees the value, never the lab.
#[tokio::test]
async fn a_vitals_reader_learns_no_lab_from_labels_groups_or_sources() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', 'LabNorte', 1) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(b"synthetic LabNorte report".to_vec())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
         values ($1, 1, 595, 842, true, 'LabNorte Informe Frecuencia cardiaca 62')",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    let n = normalize_row(
        &mut tx,
        &RowIn {
            profile_id: a.family.profile("alex"),
            printed_name: "Frecuencia cardiaca",
            printed_value: "62",
            printed_unit: Some("/min"),
            printed_range: None,
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(
                Utc.with_ymd_and_hms(2026, 3, 10, 8, 0, 0)
                    .single()
                    .ok_or_else(|| anyhow::anyhow!("date"))?
                    .fixed_offset(),
            ),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = n.observation;
    obs.category = "vital-signs".into();
    obs.document_id = Some(doc);
    // an unmapped row of the report: its group carries the lab's slug
    obs.alias_group = "frecuencia_cardiaca@labnorte".into();
    let mut src = SrcIn::new("document_region");
    src.profile_id = Some(a.family.profile("alex"));
    src.document_id = Some(doc);
    src.page_no = Some(1);
    src.bbox = Some([10.0, 20.0, 30.0, 40.0]);
    src.label = Some("LabNorte · 2026-03-10 · p1".into());
    src.actor_kind = "system".into();
    let committed = commit_observation(&mut tx, &obs, &SrcRef::New(src), CommitOptions::new("person")).await?;
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(vec!["read:vitals".to_string(), "read:documents_text".to_string()])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let paths = [
        "/profiles/alex/observations?category=vital-signs".to_string(),
        "/profiles/alex/trend?code=frecuencia_cardiaca@labnorte&window=all".to_string(),
        format!("/sources/{}?include_text=true", committed.src_id),
    ];
    let mut leaks = Vec::new();
    for uri in &paths {
        let (s, own) = get(&a, "alex", uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {own}");
        assert!(
            own.to_string().contains("LabNorte"),
            "{uri} hides the lab from its owner: {own}"
        );
        // sam knows the group only as it is shown to sam: with the lab hidden
        let theirs = uri.replace("@labnorte", "@provider");
        let (s, other) = get(&a, "sam", &theirs).await?;
        assert_eq!(s, StatusCode::OK, "{theirs}: {other}");
        if other.to_string().to_lowercase().contains("labnorte") {
            leaks.push((uri.as_str(), other));
        }
    }
    assert!(leaks.is_empty(), "these answers name the lab: {leaks:#?}");
    let (_, list) = get(&a, "sam", &paths[0]).await?;
    assert_eq!(
        list["items"][0]["src_label"],
        json!("Lab report · 2026-03-10 · p1"),
        "{list}"
    );
    assert_eq!(
        list["items"][0]["alias_group"],
        json!("frecuencia_cardiaca@provider"),
        "{list}"
    );
    let (_, source) = get(&a, "sam", &paths[2]).await?;
    assert_eq!(source["document"]["provider_name"], Value::Null, "{source}");
    assert_eq!(source["label"], json!("Lab report · 2026-03-10 · p1"), "{source}");
    assert_eq!(source["text"], Value::Null, "{source}");
    Ok(())
}

/// A vital sign of alex's read from one document: a `doc_type` document from `provider`, cited by a
/// source of `kind` labelled `label`, the row in alias group `group` on 2026-03-`day`.
#[allow(clippy::too_many_arguments)]
async fn cited_vital(
    c: &mut PgConnection,
    a: &App,
    doc_type: Option<&str>,
    provider: &str,
    kind: &str,
    label: &str,
    group: &str,
    day: u32,
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    cited_row(c, a, doc_type, provider, kind, label, group, day, |_| {}).await
}

/// [`cited_vital`], with `edit` applied to the row before it is stored.
#[allow(clippy::too_many_arguments)]
async fn cited_row(
    c: &mut PgConnection,
    a: &App,
    doc_type: Option<&str>,
    provider: &str,
    kind: &str,
    label: &str,
    group: &str,
    day: u32,
    edit: impl FnOnce(&mut ownhealth_core::observations::ObservationIn),
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    let alex = a.family.profile("alex");
    let doc: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, $4, $5, 1) returning id",
    )
    .bind(a.family.household_id)
    .bind(alex)
    .bind(format!("synthetic {provider} {group} {day}").into_bytes())
    .bind(doc_type)
    .bind(provider)
    .fetch_one(&mut *c)
    .await?;
    let n = normalize_row(
        c,
        &RowIn {
            profile_id: alex,
            printed_name: "Frecuencia cardiaca",
            printed_value: "62",
            printed_unit: Some("/min"),
            printed_range: None,
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(
                Utc.with_ymd_and_hms(2026, 3, day, 8, 0, 0)
                    .single()
                    .ok_or_else(|| anyhow::anyhow!("date"))?
                    .fixed_offset(),
            ),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = n.observation;
    obs.category = "vital-signs".into();
    obs.document_id = Some(doc);
    obs.alias_group = group.into();
    edit(&mut obs);
    let mut src = SrcIn::new(kind);
    src.profile_id = Some(alex);
    src.document_id = Some(doc);
    if kind == "document_region" {
        src.page_no = Some(1);
        src.bbox = Some([10.0, 20.0, 30.0, 40.0]);
    } else {
        src.import_ref = Some(format!("bundle-{day}/Observation/hr-{day}"));
    }
    src.label = Some(label.into());
    src.actor_kind = "system".into();
    Ok(commit_observation(c, &obs, &SrcRef::New(src), CommitOptions::new("person")).await?)
}

/// Sam's grant on alex's profile.
async fn grant_sam(c: &mut PgConnection, a: &App, role: &str, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = $3, categories = $4 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(role)
        .bind(categories.iter().map(|c| c.to_string()).collect::<Vec<_>>())
        .execute(c)
        .await?;
    Ok(())
}

/// A FHIR import names the connection it came from in its source label. The connection is the
/// issuer of the import, so a reader without the import's scope sees the resource type and day only.
#[tokio::test]
async fn a_vitals_reader_learns_no_connection_from_a_fhir_import_label() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let label = "Hospital Norte portal · Observation · 2026-03-10";
    let committed = cited_vital(
        &mut tx,
        &a,
        None,
        "Hospital Norte portal",
        "fhir_import",
        label,
        "heart_rate",
        10,
    )
    .await?;
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let paths = [
        "/profiles/alex/observations?category=vital-signs".to_string(),
        format!("/sources/{}", committed.src_id),
    ];
    for uri in &paths {
        let (s, own) = get(&a, "alex", uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {own}");
        assert!(
            own.to_string().contains(label),
            "{uri} hides the label from its owner: {own}"
        );
        let (s, other) = get(&a, "sam", uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {other}");
        assert!(
            !other.to_string().contains("Hospital Norte"),
            "{uri} names the connection: {other}"
        );
    }
    let neutral = json!("FHIR import · Observation · 2026-03-10");
    let (_, list) = get(&a, "sam", &paths[0]).await?;
    assert_eq!(list["items"][0]["src_label"], neutral, "{list}");
    let (_, source) = get(&a, "sam", &paths[1]).await?;
    assert_eq!(source["label"], neutral, "{source}");
    Ok(())
}

/// A reader shown `name@provider` for a lab it may not see can open that series: the list and the
/// trend take the shown group and answer with every group behind it, as one series that names no lab.
#[tokio::test]
async fn a_vitals_reader_opens_a_group_whose_lab_is_hidden() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, day) in [("LabNorte", 10), ("LabSur", 12)] {
        let slug = provider.to_lowercase();
        let label = format!("{provider} · 2026-03-{day} · p1");
        let group = format!("frecuencia_cardiaca@{slug}");
        cited_vital(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            day,
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let (s, list) = get(
        &a,
        "sam",
        "/profiles/alex/observations?alias_group=frecuencia_cardiaca@provider",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map_or(0, Vec::len), 2, "{list}");
    let (s, trend) = get(
        &a,
        "sam",
        "/profiles/alex/trend?code=frecuencia_cardiaca@provider&window=all",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"].as_array().map_or(0, Vec::len), 2, "{trend}");
    assert_eq!(trend["alias_group"], json!("frecuencia_cardiaca@provider"), "{trend}");
    for answer in [&list, &trend] {
        let text = answer.to_string().to_lowercase();
        assert!(!text.contains("labnorte") && !text.contains("labsur"), "{answer}");
    }
    // a reader of lab reports names the lab itself: `@provider` finds no group of a named lab
    let (s, owner) = get(
        &a,
        "alex",
        "/profiles/alex/observations?alias_group=frecuencia_cardiaca@provider",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{owner}");
    assert_eq!(owner["items"], json!([]), "{owner}");
    Ok(())
}

/// A reader who may not see a lab cannot test lab names. A group that names a lab the reader may not
/// see, or a hidden group whose only results the reader may not read, answers as a group that does
/// not exist: the list is empty and the trend is not found, for a real lab and a made-up one alike.
#[tokio::test]
async fn a_vitals_reader_cannot_confirm_a_lab_by_naming_its_group() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let label = "LabNorte · 2026-03-10 · p1";
    let lab = Some("lab_report");
    cited_vital(
        &mut tx,
        &a,
        lab,
        "LabNorte",
        "document_region",
        label,
        "frecuencia_x@labnorte",
        10,
    )
    .await?;
    cited_row(
        &mut tx,
        &a,
        lab,
        "LabNorte",
        "document_region",
        label,
        "secreto_x@labnorte",
        11,
        |o| {
            o.category = "laboratory".into();
        },
    )
    .await?;
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    // (what names a real hidden group, the same with a made-up lab or name)
    for (path, real, made_up) in [
        (
            "/profiles/alex/observations?alias_group=",
            "frecuencia_x@labnorte",
            "frecuencia_x@labsur",
        ),
        (
            "/profiles/alex/trend?window=all&code=",
            "frecuencia_x@labnorte",
            "frecuencia_x@labsur",
        ),
        (
            "/profiles/alex/trend?window=all&code=",
            "secreto_x@labnorte",
            "secreto_x@labsur",
        ),
        (
            "/profiles/alex/trend?window=all&code=",
            "secreto_x@provider",
            "nada_x@provider",
        ),
        (
            "/profiles/alex/observations?alias_group=",
            "secreto_x@provider",
            "nada_x@provider",
        ),
    ] {
        let (s_real, got_real) = get(&a, "sam", &format!("{path}{real}")).await?;
        let (s_made, got_made) = get(&a, "sam", &format!("{path}{made_up}")).await?;
        assert_eq!(
            (s_real, got_real.to_string().replace(real, made_up)),
            (s_made, got_made.to_string()),
            "{path}{real} answers apart from {made_up}"
        );
    }
    // a reader of lab reports still opens the group by its lab
    let (s, trend) = get(&a, "alex", "/profiles/alex/trend?window=all&code=frecuencia_x@labnorte").await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"].as_array().map_or(0, Vec::len), 1, "{trend}");
    let (s, list) = get(&a, "alex", "/profiles/alex/observations?alias_group=secreto_x@labnorte").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().map_or(0, Vec::len), 1, "{list}");
    Ok(())
}

/// Two labs the reader may not see print one unmapped vital sign in different units. The merged
/// series has no unit to convert to, so it keeps the most common unit and says it skipped the other,
/// as get_trend does, instead of drawing both on one axis.
#[tokio::test]
async fn a_merged_series_in_two_units_keeps_the_most_common_one() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, day, value, unit) in [
        ("LabA", 10, "50", "mg/dL"),
        ("LabA", 11, "52", "mg/dL"),
        ("LabB", 12, "2.5", "mmol/L"),
    ] {
        let label = format!("{provider} · 2026-03-{day} · p1");
        let group = format!("indice_q@{}", provider.to_lowercase());
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            day,
            |o| {
                o.printed_value = value.into();
                o.value_num = value.parse().ok();
                o.printed_unit = Some(unit.into());
                o.unit_ucum = Some(unit.into());
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
            },
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let (s, trend) = get(
        &a,
        "sam",
        "/profiles/alex/trend?window=all&lang=en&code=indice_q@provider",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["unit"], json!("mg/dL"), "{trend}");
    let points = trend["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{trend}");
    assert!(points.iter().all(|p| p["unit"] == json!("mg/dL")), "{trend}");
    assert!(
        trend["limitations"].as_array().is_some_and(|l| l
            .iter()
            .any(|x| x.as_str().is_some_and(|x| x.contains("does not convert to mg/dL")))),
        "{trend}"
    );
    Ok(())
}

/// A caregiver who corrects a vital sign read from a lab report gets the corrected row back. Its
/// unmapped group takes the lab's slug from the report, so the answer hides it as every read does.
#[tokio::test]
async fn a_vitals_writer_learns_no_lab_from_a_correction() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let committed = cited_vital(
        &mut tx,
        &a,
        Some("lab_report"),
        "LabNorte",
        "document_region",
        "LabNorte · 2026-03-10 · p1",
        "frecuencia_cardiaca@labnorte",
        10,
    )
    .await?;
    grant_sam(&mut tx, &a, "caregiver", &["read:vitals"]).await?;
    tx.commit().await?;
    let body = json!({
        "name": "Indice sintetico Q",
        "value": "61",
        "unit": "/min",
        "effective_at": "2026-03-10T08:00:00+00:00",
        "category": "vital-signs",
        "corrects": committed.id,
        "reason": "typo",
    });
    let (s, out) = post(&a, "sam", "/profiles/alex/manual-observations", body).await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    let group = out["alias_group"].as_str().unwrap_or_default();
    assert!(group.ends_with("@provider"), "{out}");
    assert!(!out.to_string().to_lowercase().contains("labnorte"), "{out}");
    // the row itself keeps the report's slug: only the answer hides it
    let stored: String = sqlx::query_scalar("select alias_group from observation where id = $1::uuid")
        .bind(out["id"].as_str().unwrap_or_default())
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(stored.ends_with("@labnorte"), "{stored}");
    Ok(())
}

/// Inside one lab the last change is judged against the RCV and the person's usual level; a switch
/// to another lab is not judged, and the answer says why.
#[tokio::test]
async fn a_lab_switch_is_not_judged_as_a_change() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (day, v) in [
        ("2026-01-10", "100"),
        ("2026-03-10", "102"),
        ("2026-05-10", "101"),
        ("2026-07-10", "140"),
    ] {
        lab_row(&mut tx, &a.family, "LabNorte", day, v).await?;
    }
    tx.commit().await?;
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    let st = &t["stats"];
    assert_eq!(
        (&st["exceeds_rcv"], &st["method_change"]),
        (&json!(true), &json!(false)),
        "{st}"
    );
    // set point 101, half width 101 * 1.96 * sqrt(8.46^2 + 1.77^2) % * sqrt(1 + 1/3) = 19.76
    assert_eq!(
        st["baseline"],
        json!({"set_point": 101.0, "low": 81.24, "high": 120.76, "n": 3, "outside": true, "rule": "baseline.personal",
               "cite": "https://doi.org/10.1093/clinchem/hvaa233"}),
        "{st}"
    );
    let mut tx = a.rt.pool.begin().await?;
    lab_row(&mut tx, &a.family, "Hospital Norte", "2026-09-10", "104").await?;
    tx.commit().await?;
    let (_, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&lang=es").await?;
    let st = &t["stats"];
    assert_eq!(
        (&st["exceeds_rcv"], &st["method_change"]),
        (&Value::Null, &json!(true)),
        "{st}"
    );
    assert!(st["baseline"].is_null(), "{st}");
    let last = t["points"]
        .as_array()
        .and_then(|p| p.last())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&last["lab"], &last["method_change"]),
        (&json!("Hospital Norte"), &json!(true))
    );
    assert!(
        t["limitations"].as_array().is_some_and(|l| l
            .iter()
            .any(|x| x.as_str().is_some_and(|x| x.contains("otro método o laboratorio")))),
        "{t}"
    );
    Ok(())
}

#[tokio::test]
async fn a_censored_latest_result_adds_no_lab_switch_limitation() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    lab_row(&mut tx, &a.family, "LabNorte", "2026-03-10", "90").await?;
    lab_row(&mut tx, &a.family, "Hospital Norte", "2026-04-10", "<180").await?;
    tx.commit().await?;

    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&lang=en").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    let point = trend["points"].as_array().and_then(|p| p.last()).expect("latest point");
    assert_eq!(point["comparator"], "<");
    assert_eq!(point["method_change"], true);
    let stats = &trend["stats"];
    assert!(stats["rcv_pct"].is_number(), "{stats}");
    assert!(stats["last_vs_previous_pct"].is_null(), "{stats}");
    assert!(stats["exceeds_rcv"].is_null(), "{stats}");
    assert_eq!(stats["method_change"], false, "{stats}");
    assert!(
        trend["limitations"].as_array().is_some_and(|limitations| limitations
            .iter()
            .all(|entry| !entry.as_str().is_some_and(|s| s.contains("different method or lab")))),
        "{trend}"
    );
    Ok(())
}

/// The usual level reads every earlier result of the same lab and method, as the state flag does,
/// whatever window the chart asks for.
#[tokio::test]
async fn the_usual_level_does_not_depend_on_the_window() -> R {
    let a = app().await?;
    let today = chrono::Local::now().date_naive();
    let mut tx = a.rt.pool.begin().await?;
    for (days_ago, v) in [(1825, "100"), (1460, "102"), (1095, "101"), (730, "100"), (30, "140")] {
        let day = (today - chrono::Days::new(days_ago)).format("%Y-%m-%d").to_string();
        lab_row(&mut tx, &a.family, "LabNorte", &day, v).await?;
    }
    tx.commit().await?;
    let mut seen = Vec::new();
    for window in ["P1Y", "P3Y", "P10Y"] {
        let (s, t) = get(&a, "alex", &format!("/profiles/alex/trend?code=ldl_c&window={window}")).await?;
        assert_eq!(s, StatusCode::OK, "{t}");
        seen.push(t["stats"]["baseline"].clone());
    }
    // set point 100.75 from the four earlier results, even when the window shows only the last one
    assert_eq!(
        (&seen[0]["n"], &seen[0]["set_point"], &seen[0]["outside"]),
        (&json!(4), &json!(100.75), &json!(true)),
        "{seen:?}"
    );
    assert!(seen.iter().all(|b| *b == seen[0]), "{seen:?}");
    Ok(())
}

/// A last result printed with no unit has no chart unit to compare in, so there is no usual level.
#[tokio::test]
async fn a_result_with_no_unit_gets_no_usual_level() -> R {
    let a = app().await?;
    let today = chrono::Local::now().date_naive();
    let mut tx = a.rt.pool.begin().await?;
    for (days_ago, v, unit) in [
        (900, "100", Some("mg/dL")),
        (800, "102", Some("mg/dL")),
        (700, "101", Some("mg/dL")),
        (30, "300", None),
    ] {
        let day = (today - chrono::Days::new(days_ago)).format("%Y-%m-%d").to_string();
        lab_row_in(&mut tx, &a.family, "LabNorte", &day, v, unit).await?;
    }
    tx.commit().await?;
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=P1Y").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert!(t["stats"]["baseline"].is_null(), "{t}");
    Ok(())
}

/// Two results on the same day are ordered as the engine orders them, by when they were recorded,
/// so the last point the trend judges is the one the state flag judges.
#[tokio::test]
async fn results_on_one_day_keep_the_order_they_were_recorded_in() -> R {
    let a = app().await?;
    // find a pair whose id order is the reverse of its recording order; each insert is its own transaction
    let mut found = false;
    for i in 1..=30 {
        let day = format!("2026-01-{i:02}");
        let mut ids = Vec::new();
        for v in ["100", "140"] {
            let mut tx = a.rt.pool.begin().await?;
            lab_row(&mut tx, &a.family, "LabNorte", &day, v).await?;
            tx.commit().await?;
            let id: uuid::Uuid = sqlx::query_scalar(
                "select id from observation where alias_group = 'ldl_c' order by recorded_at desc limit 1",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            ids.push(id.to_string());
        }
        if ids[0] > ids[1] {
            found = true;
            break;
        }
    }
    assert!(found, "no pair with ids in reverse recording order");
    let (_, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=P10Y").await?;
    let last = t["points"]
        .as_array()
        .and_then(|p| p.last())
        .cloned()
        .unwrap_or_default();
    assert_eq!(last["value"], json!(140.0), "{t}");
    Ok(())
}

#[tokio::test]
async fn test_scopes_are_enforced() -> R {
    let a = app().await?;
    seed(&a).await?;
    // a token with read:summary only: REST refuses tokens outright
    let token = ownhealth_auth::tokens::create_token(
        &mut *a.rt.pool.acquire().await?,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "summary only",
            profile_ids: vec![a.family.profile("alex")],
            scopes: vec!["read:summary".into()],
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "es",
            units: "si",
        },
    )
    .await?
    .plaintext;
    for uri in ["/profiles/alex/observations", "/profiles/alex/trend?code=ldl_c"] {
        let req = Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())?;
        assert_eq!(send(&a, req).await?.0, StatusCode::FORBIDDEN, "{uri}");
    }
    // a viewer on Alex: read:summary only
    let (s, _) = get(&a, "sam", "/profiles/alex/observations").await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn test_add_alias_relinks() -> R {
    let a = app().await?;
    {
        let mut tx = a.rt.pool.begin().await?;
        row(
            &mut tx,
            &a.family,
            "2026-09-14",
            "Coles LDL calc.",
            "97",
            "mg/dL",
            "< 130",
        )
        .await?;
        tx.commit().await?;
    }
    let body = json!({"profile": "alex", "alias": "Coles LDL calc.", "alias_group": "ldl_c", "lang": "es", "loinc": "13457-7"});
    let (s, r) = post(&a, "alex", "/aliases", body).await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["rederived"], 1);
    let (_, items) = get(&a, "alex", "/profiles/alex/observations?alias_group=ldl_c").await?;
    let loincs: Vec<&Value> = items["items"]
        .as_array()
        .map(|v| v.iter().map(|i| &i["loinc"]).collect())
        .unwrap_or_default();
    assert_eq!(loincs, vec![&json!("13457-7")]);
    let (s, bad) = post(
        &a,
        "alex",
        "/aliases",
        json!({"profile": "alex", "alias": "x", "alias_group": "nope"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad["detail"]["code"], "bad_input");
    let (s, _) = post(
        &a,
        "sam",
        "/aliases",
        json!({"profile": "alex", "alias": "y", "alias_group": "ldl_c"}),
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn test_a_window_too_large_for_the_calendar_is_refused() -> R {
    let a = app().await?;
    seed(&a).await?;
    // a window ending in a multi-byte char is a 422, not a panic
    for window in ["P99999Y", "P9999999D", "P1%C3%A9", "P%C3%A9"] {
        let (s, r) = get(&a, "alex", &format!("/profiles/alex/trend?code=ldl_c&window={window}")).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{window}");
        assert_eq!(r["detail"]["code"], "bad_input", "{window} {r}");
    }
    Ok(())
}

#[tokio::test]
async fn test_browser_reads_and_alias_additions_are_audited_as_ui() -> R {
    let a = app().await?;
    seed(&a).await?;
    assert_eq!(get(&a, "alex", "/profiles/alex/observations").await?.0, StatusCode::OK);
    let (s, r) = post(
        &a,
        "alex",
        "/aliases",
        json!({"profile": "alex", "alias": "LDL directo", "alias_group": "ldl_c"}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    let vias: Vec<(String, Vec<String>)> = sqlx::query_as(
        "select action, array_agg(distinct via) from audit_event where actor_id = $1 \
         and action in ('read', 'alias_add') and resource_type in ('observation', 'analyte_alias') \
         group by action order by action",
    )
    .bind(a.family.user("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(
        vias,
        vec![
            ("alias_add".into(), vec!["ui".into()]),
            ("read".into(), vec!["ui".into()])
        ]
    );
    Ok(())
}

#[tokio::test]
async fn test_pretty_unit_and_bad_query_values() -> R {
    use ownhealth_api::routes::observations::pretty_unit;
    assert_eq!(pretty_unit("10*3/uL"), "10³/µL");
    assert_eq!(pretty_unit("u[IU]/mL"), "µIU/mL");
    assert_eq!(pretty_unit("{INR}"), "");
    assert_eq!(pretty_unit("mL/min/{1.73_m2}"), "mL/min/1.73 m²");
    assert_eq!(pretty_unit("umol/L"), "µmol/L");
    assert_eq!(pretty_unit("mU/L"), "mU/L");
    let a = app().await?;
    let (s, r) = get(&a, "alex", "/profiles/alex/observations?units=metric").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r["detail"][0]["loc"], json!(["query", "units"]));
    let (s, r) = get(&a, "alex", "/profiles/alex/observations?category=nope").await?;
    assert_eq!(
        (s, &r["detail"]["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("bad_input"))
    );
    Ok(())
}

/// A `lang` the registry does not hold is refused on the list and the trend; an empty one counts as
/// absent, and an absent one reads Spanish, these routes' default.
#[tokio::test]
async fn a_lang_outside_the_registry_is_refused_and_an_empty_one_reads_the_default() -> R {
    let a = app().await?;
    seed(&a).await?;
    for route in [
        "/profiles/alex/observations?",
        "/profiles/alex/trend?code=LOINC:13457-7&window=P5Y&",
    ] {
        for bad in ["xx", "en-US"] {
            let (s, out) = get(&a, "alex", &format!("{route}lang={bad}")).await?;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{route}{bad}: {out}");
            assert_eq!(
                (&out["detail"][0]["type"], &out["detail"][0]["loc"]),
                (&json!("literal_error"), &json!(["query", "lang"])),
                "{out}"
            );
        }
    }
    for tail in ["", "&lang="] {
        let uri = format!("/profiles/alex/trend?code=LOINC:13457-7&window=P5Y{tail}");
        let (s, t) = get(&a, "alex", &uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {t}");
        assert!(
            t["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|x| x.as_str().unwrap_or_default().contains("masa molar de C27H46O")),
            "{uri}: {t}"
        );
        let (s, out) = get(&a, "alex", &format!("/profiles/alex/observations?q=LDL{tail}")).await?;
        assert_eq!(s, StatusCode::OK, "{tail}: {out}");
    }
    Ok(())
}

/// A merged series (`name@provider`) draws the groups behind it. Each point carries its own group's
/// status on its day, as that group's own trend shows it, never the status of another group that has
/// a result on the same day.
#[tokio::test]
async fn a_merged_series_gives_each_point_its_own_groups_status() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, value, flag) in [("LabA", "150", Some("H")), ("LabB", "60", None)] {
        let label = format!("{provider} · 2026-03-10 · p1");
        let group = format!("indice_s@{}", provider.to_lowercase());
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            10,
            |o| {
                o.printed_value = value.into();
                o.value_num = value.parse().ok();
                o.printed_unit = Some("mg/dL".into());
                o.unit_ucum = Some("mg/dL".into());
                o.printed_ref_range = Some("50 - 100".into());
                o.ref_low = "50".parse().ok();
                o.ref_high = "100".parse().ok();
                o.interpretation = flag.map(String::from);
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
            },
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    // each group's own status, from its owner, who opens each lab's group by its name
    let mut own = std::collections::HashMap::new();
    for slug in ["laba", "labb"] {
        let (s, t) = get(
            &a,
            "alex",
            &format!("/profiles/alex/trend?window=all&code=indice_s@{slug}"),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{t}");
        let p = &t["points"][0];
        own.insert(p["value"].to_string(), p["status"].clone());
    }
    assert_ne!(own.get("150.0"), own.get("60.0"), "the two groups must differ: {own:?}");
    let (s, merged) = get(&a, "sam", "/profiles/alex/trend?window=all&code=indice_s@provider").await?;
    assert_eq!(s, StatusCode::OK, "{merged}");
    let points = merged["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{merged}");
    for p in &points {
        assert_eq!(Some(&p["status"]), own.get(&p["value"].to_string()), "{merged}");
    }
    Ok(())
}

/// A row whose unit the normalizer could not read keeps the unit as printed. Two such units are two
/// units, not one: a merged series keeps the most common one and skips the other, never drawing both
/// on one axis, as it does for two units it can read.
#[tokio::test]
async fn printed_units_the_normalizer_could_not_read_stay_apart() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, day, value, unit) in [
        ("LabA", 10, "50", "u-alfa"),
        ("LabA", 11, "52", "u-alfa"),
        ("LabB", 12, "2.5", "u-beta"),
    ] {
        let label = format!("{provider} · 2026-03-{day} · p1");
        let group = format!("indice_u@{}", provider.to_lowercase());
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            day,
            |o| {
                o.printed_value = value.into();
                o.value_num = value.parse().ok();
                o.printed_unit = Some(unit.into());
                o.unit_ucum = None;
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
            },
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let (s, trend) = get(
        &a,
        "sam",
        "/profiles/alex/trend?window=all&lang=en&code=indice_u@provider",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["unit"], json!("u-alfa"), "{trend}");
    let points = trend["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{trend}");
    assert!(points.iter().all(|p| p["unit"] == json!("u-alfa")), "{trend}");
    assert!(
        trend["limitations"].as_array().is_some_and(|l| l
            .iter()
            .any(|x| x.as_str().is_some_and(|x| x.contains("does not convert to u-alfa")))),
        "{trend}"
    );
    // the change is not computed across the two units
    assert_eq!(trend["stats"]["last_vs_previous_pct"], json!(4.0), "{trend}");
    Ok(())
}

/// One group can stand on reports of different kinds: `pulso_m@labnorte` on a lab report and on a
/// discharge letter. A reader who may open the letter but not lab reports sees the group's lab hidden
/// on every row, by the rule that also opens a group by name, so each name it is shown opens the
/// series again and no row names a lab the rest of the answer hides.
#[tokio::test]
async fn every_row_shows_its_group_by_the_rule_that_reopens_it() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    cited_vital(
        &mut tx,
        &a,
        Some("lab_report"),
        "LabNorte",
        "document_region",
        "LabNorte · 2026-03-10 · p1",
        "pulso_m@labnorte",
        10,
    )
    .await?;
    cited_vital(
        &mut tx,
        &a,
        Some("discharge"),
        "Hospital Norte",
        "document_region",
        "Hospital Norte · 2026-03-11 · p1",
        "pulso_m@labnorte",
        11,
    )
    .await?;
    grant_sam(&mut tx, &a, "viewer", &["read:vitals", "read:records"]).await?;
    tx.commit().await?;
    let (s, list) = get(&a, "sam", "/profiles/alex/observations?category=vital-signs").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let items = list["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 2, "{list}");
    assert!(!list.to_string().to_lowercase().contains("labnorte"), "{list}");
    for item in &items {
        let group = item["alias_group"].as_str().unwrap_or_default();
        let (s, again) = get(&a, "sam", &format!("/profiles/alex/observations?alias_group={group}")).await?;
        assert_eq!(s, StatusCode::OK, "{again}");
        assert_eq!(
            again["items"].as_array().map_or(0, Vec::len),
            2,
            "{group} does not open: {again}"
        );
    }
    // the owner, who may open lab reports, sees the lab on both rows
    let (_, own) = get(&a, "alex", "/profiles/alex/observations?category=vital-signs").await?;
    let groups: Vec<&Value> = own["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| &i["alias_group"])
        .collect();
    assert_eq!(groups, [&json!("pulso_m@labnorte"); 2], "{own}");
    Ok(())
}

/// A merged series judges each group's points by that group's own history. A first result with no
/// range and no lab flag stays unassessed even when another group behind the series was measured
/// earlier, as it does in its own group's trend.
#[tokio::test]
async fn a_merged_series_keeps_each_groups_measurement_history_apart() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, day, value, range) in [("LabA", 10, "150", true), ("LabB", 11, "60", false)] {
        let label = format!("{provider} · 2026-03-{day} · p1");
        let group = format!("indice_h@{}", provider.to_lowercase());
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            day,
            |o| {
                o.printed_value = value.into();
                o.value_num = value.parse().ok();
                o.printed_unit = Some("mg/dL".into());
                o.unit_ucum = Some("mg/dL".into());
                if range {
                    o.printed_ref_range = Some("50 - 100".into());
                    o.ref_low = "50".parse().ok();
                    o.ref_high = "100".parse().ok();
                    o.interpretation = Some("H".into());
                } else {
                    o.printed_ref_range = None;
                    o.ref_low = None;
                    o.ref_high = None;
                    o.interpretation = None;
                }
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
            },
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let (s, own) = get(&a, "alex", "/profiles/alex/trend?window=all&code=indice_h@labb").await?;
    assert_eq!(s, StatusCode::OK, "{own}");
    assert_eq!(own["points"][0]["status"], Value::Null, "{own}");
    let (s, merged) = get(&a, "sam", "/profiles/alex/trend?window=all&code=indice_h@provider").await?;
    assert_eq!(s, StatusCode::OK, "{merged}");
    let points = merged["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{merged}");
    assert_ne!(
        points[0]["status"],
        Value::Null,
        "the measured group is judged: {merged}"
    );
    assert_eq!(points[1]["value"], json!(60.0), "{merged}");
    assert_eq!(points[1]["status"], Value::Null, "{merged}");
    Ok(())
}

/// Two units printed equally often: a merged series keeps the one seen first, the oldest.
#[tokio::test]
async fn a_tie_between_two_units_keeps_the_oldest() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    for (provider, day, value, unit) in [("LabA", 10, "50", "u-beta"), ("LabB", 12, "2.5", "u-alfa")] {
        let label = format!("{provider} · 2026-03-{day} · p1");
        let group = format!("indice_t@{}", provider.to_lowercase());
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            provider,
            "document_region",
            &label,
            &group,
            day,
            |o| {
                o.printed_value = value.into();
                o.value_num = value.parse().ok();
                o.printed_unit = Some(unit.into());
                o.unit_ucum = None;
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
            },
        )
        .await?;
    }
    grant_sam(&mut tx, &a, "viewer", &["read:vitals"]).await?;
    tx.commit().await?;
    let (s, trend) = get(
        &a,
        "sam",
        "/profiles/alex/trend?window=all&lang=en&code=indice_t@provider",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["unit"], json!("u-beta"), "{trend}");
    Ok(())
}

/// The trend reads a received value's unit as rederive and the rules do: the unit a reviewer
/// corrected it to, not the code its source sent. Bounds sent for the old unit are not drawn on the
/// corrected value; bounds typed for the corrected unit are.
#[tokio::test]
async fn the_trend_reads_a_reviewed_unit_over_the_code_sent() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let sent = json!({
        "resourceType": "Observation", "id": "synthetic-glucose", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "valueQuantity": {"value": 5.5, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
    });
    for (day, low, high, basis) in [
        (
            10,
            "70",
            "100",
            ownhealth_normalize::read_basis(
                ownhealth_normalize::BoundsSource::Received,
                Some(ownhealth_normalize::UnitInput::Ucum("mg/dL")),
                "en",
            ),
        ),
        (
            11,
            "3.9",
            "5.5",
            ownhealth_normalize::read_basis(
                ownhealth_normalize::BoundsSource::Typed,
                Some(ownhealth_normalize::UnitInput::Display("mmol/L")),
                "en",
            ),
        ),
    ] {
        let sent = sent.clone();
        cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            "LabA",
            "fhir_import",
            &format!("LabA · 2026-03-{day}"),
            "indice_q@laba",
            day,
            |o| {
                o.category = "laboratory".into();
                o.printed_value = "5.5".into();
                o.value_num = "5.5".parse().ok();
                o.printed_unit = Some("mmol/L".into());
                o.unit_ucum = Some("mmol/L".into());
                o.value_canonical = None;
                o.unit_canonical = None;
                o.loinc = None;
                o.ref_low = low.parse().ok();
                o.ref_high = high.parse().ok();
                let mut basis = basis;
                basis.carried_ucum = Some("mmol/L".into());
                o.ref_basis = Some(basis);
                o.interpretation = None;
                o.fhir = Some(ownhealth_core::fhir::Received::new(sent));
            },
        )
        .await?;
    }
    tx.commit().await?;
    let (s, trend) = get(&a, "alex", "/profiles/alex/trend?window=all&lang=en&code=indice_q@laba").await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    let points = trend["points"].as_array().cloned().unwrap_or_default();
    assert_eq!(points.len(), 2, "{trend}");
    let bounds = |p: &Value| (p["ref_low"].clone(), p["ref_high"].clone());
    assert_eq!(
        bounds(&points[0]),
        (Value::Null, Value::Null),
        "bounds sent in mg/dL drawn on a value corrected to mmol/L: {trend}"
    );
    assert_ne!(
        bounds(&points[1]).0,
        Value::Null,
        "bounds typed in the corrected unit hidden: {trend}"
    );
    Ok(())
}

async fn typed_row(
    c: &mut PgConnection,
    f: &Family,
    who: &str,
    name: &str,
) -> anyhow::Result<ownhealth_normalize::Normalized> {
    let when = Utc
        .with_ymd_and_hms(2026, 9, 14, 8, 0, 0)
        .single()
        .ok_or_else(|| anyhow::anyhow!("date"))?;
    Ok(normalize_row(
        c,
        &RowIn {
            profile_id: f.profile(who),
            printed_name: name,
            printed_value: "92",
            printed_unit: Some("mg/dL"),
            printed_range: None,
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::unspecified(when.fixed_offset()),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?)
}

/// core-data-23: an alias reaches only the profiles its author may review. By default it is saved
/// for the profile under review; sharing it with the household needs review access to every profile.
#[tokio::test]
async fn an_alias_stays_inside_the_reviewers_remit() -> R {
    let a = app().await?;
    let group_of = |rows: &Value| rows["items"][0]["alias_group"].as_str().unwrap_or_default().to_string();
    {
        let mut tx = a.rt.pool.begin().await?;
        for who in ["lucia", "sam"] {
            let n = typed_row(&mut tx, &a.family, who, "Synth KDX").await?;
            commit_observation(
                &mut tx,
                &n.observation,
                &SrcRef::New(SrcIn::manual(None)),
                CommitOptions::new("person"),
            )
            .await?;
        }
        tx.commit().await?;
    }
    // Alex reviews Lucía, not Sam
    let body = json!({"profile": "lucia", "alias": "Synth KDX", "alias_group": "glucose", "lang": "es"});
    let (s, r) = post(&a, "alex", "/aliases", body.clone()).await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["rederived"], 1, "{r}");
    let (_, lucia) = get(&a, "alex", "/profiles/lucia/observations").await?;
    assert_eq!(group_of(&lucia), "glucose", "{lucia}");
    let (_, sam) = get(&a, "sam", "/profiles/sam/observations").await?;
    assert_ne!(group_of(&sam), "glucose", "{sam}");
    // a later result for Sam does not use Lucía's mapping
    let mut c = a.rt.pool.acquire().await?;
    let later = typed_row(&mut c, &a.family, "sam", "Synth KDX").await?;
    assert_ne!(later.observation.alias_group, "glucose");
    drop(c);

    // sharing with the household needs review access to every profile in it
    let mut shared = body.clone();
    shared["scope"] = json!("household");
    let (s, r) = post(&a, "alex", "/aliases", shared.clone()).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{r}");
    let (s, r) = post(
        &a,
        "alex",
        "/aliases",
        json!({"profile": "lucia", "alias": "Synth KDX", "alias_group": "glucose", "scope": "family"}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    {
        let mut c = a.rt.pool.acquire().await?;
        sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
            .bind(a.family.user("alex"))
            .bind(a.family.profile("sam"))
            .execute(&mut *c)
            .await?;
    }
    let (s, r) = post(&a, "alex", "/aliases", shared).await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (_, sam) = get(&a, "sam", "/profiles/sam/observations").await?;
    assert_eq!(group_of(&sam), "glucose", "{sam}");
    Ok(())
}

/// A trend code names no unit or specimen, so an alias saved with one still finds its group there;
/// two such aliases naming different groups still find none.
#[tokio::test]
async fn a_trend_code_finds_an_alias_saved_with_a_unit() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/trend?code=Synth%20TRX&window=all";
    let body = json!({"profile": "alex", "alias": "Synth TRX", "alias_group": "ldl_c", "lang": "es", "unit": "mg/dL"});
    let (s, r) = post(&a, "alex", "/aliases", body).await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, trend) = get(&a, "alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    assert_eq!(trend["alias_group"], json!("ldl_c"), "{trend}");
    let body = json!({"profile": "alex", "alias": "Synth TRX", "alias_group": "hdl_c", "lang": "es", "unit": "mmol/L"});
    let (s, r) = post(&a, "alex", "/aliases", body).await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, trend) = get(&a, "alex", uri).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{trend}");
    Ok(())
}

/// Two household aliases spell the same name in two languages for two groups: a name lookup on
/// the trend and the search reads the alias of the language the request asks for.
#[tokio::test]
async fn a_name_lookup_reads_the_alias_of_the_requested_language() -> R {
    let a = app().await?;
    {
        let mut tx = a.rt.pool.begin().await?;
        row(&mut tx, &a.family, "2026-05-04", "Glucosa", "92", "mg/dL", "70 - 110").await?;
        row(
            &mut tx,
            &a.family,
            "2026-05-04",
            "Proteínas totales",
            "7,1",
            "g/dL",
            "6,4 - 8,3",
        )
        .await?;
        tx.commit().await?;
    }
    for (lang, group) in [("en", "glucose"), ("es", "total_protein")] {
        let body = json!({"profile": "alex", "alias": "Synth X", "alias_group": group, "lang": lang});
        let (s, r) = post(&a, "alex", "/aliases", body).await?;
        assert_eq!(s, StatusCode::OK, "{r}");
    }
    let groups = |rows: &Value| -> Vec<String> {
        rows["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i["alias_group"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (tail, group) in [
        ("&lang=en", "glucose"),
        ("&lang=es", "total_protein"),
        ("", "total_protein"),
    ] {
        let (s, t) = get(
            &a,
            "alex",
            &format!("/profiles/alex/trend?code=Synth%20X&window=all{tail}"),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{tail}: {t}");
        assert_eq!(t["alias_group"], json!(group), "{tail}: {t}");
        let (s, o) = get(&a, "alex", &format!("/profiles/alex/observations?q=Synth%20X{tail}")).await?;
        assert_eq!(s, StatusCode::OK, "{tail}: {o}");
        assert_eq!(groups(&o), vec![group.to_string()], "{tail}: {o}");
    }
    Ok(())
}

/// Round 7 architecture (privacy): per-point trend status must use only observations in categories
/// the caller can read. A hidden-category (`laboratory`) `ldl_c` reading of `70 mg/dL` must never
/// trigger `rcv.ldl_c` (`"watch"`) on a later visible (`vital-signs`) in-range reading of `110 mg/dL`,
/// which on its own is `"ok"`.
#[tokio::test]
async fn hidden_category_reading_cannot_change_visible_trend_point_status() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    // Earlier reading in `laboratory` (hidden from `sam`, who only has `read:vitals`): in-range 70.
    cited_row(
        &mut tx,
        &a,
        None,
        "LabA",
        "manual",
        "LabA · 2026-03-01",
        "ldl_c",
        1,
        |o| {
            o.category = "laboratory".into();
            o.printed_name = "LDL Cholesterol".into();
            o.printed_value = "70".into();
            o.value_num = "70".parse().ok();
            o.printed_unit = Some("mg/dL".into());
            o.unit_ucum = Some("mg/dL".into());
            o.value_canonical = "70".parse().ok();
            o.unit_canonical = Some("mg/dL".into());
            o.printed_ref_range = Some("50 - 130".into());
            o.ref_low = "50".parse().ok();
            o.ref_high = "130".parse().ok();
            o.interpretation = Some("N".into());
        },
    )
    .await?;
    // Later reading in `vital-signs` (visible to `sam`), same lab so `rcv.ldl_c` applies:
    // in-range 110 (+57% > 24% RCV for ldl_c).
    cited_row(
        &mut tx,
        &a,
        None,
        "LabA",
        "manual",
        "LabA · 2026-03-10",
        "ldl_c",
        10,
        |o| {
            o.category = "vital-signs".into();
            o.printed_name = "LDL Cholesterol".into();
            o.printed_value = "110".into();
            o.value_num = "110".parse().ok();
            o.printed_unit = Some("mg/dL".into());
            o.unit_ucum = Some("mg/dL".into());
            o.value_canonical = "110".parse().ok();
            o.unit_canonical = Some("mg/dL".into());
            o.printed_ref_range = Some("50 - 130".into());
            o.ref_low = "50".parse().ok();
            o.ref_high = "130".parse().ok();
            o.interpretation = Some("N".into());
        },
    )
    .await?;
    // Restrict `sam` on `alex`'s profile to `read:vitals` only (cannot read `laboratory`).
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(vec!["read:vitals".to_string()])
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let uri = "/profiles/alex/trend?code=ldl_c&window=all";
    // Owner (`alex`) sees both readings: +57% jump triggers rcv.ldl_c ("watch").
    let (s, alex_trend) = get(&a, "alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{alex_trend}");
    let alex_pts = alex_trend["points"].as_array().expect("alex points");
    assert_eq!(alex_pts.len(), 2, "{alex_trend}");
    let alex_second_status = alex_pts[1]["status"].as_str().expect("alex status");

    // Restricted reader (`sam`) sees ONLY the `vital-signs` reading: in-range alone is "ok".
    let (s, sam_trend) = get(&a, "sam", uri).await?;
    assert_eq!(s, StatusCode::OK, "{sam_trend}");
    let sam_pts = sam_trend["points"].as_array().expect("sam points");
    assert_eq!(sam_pts.len(), 1, "{sam_trend}");
    let sam_status = sam_pts[0]["status"].as_str().expect("sam status");
    assert_ne!(
        sam_status, alex_second_status,
        "hidden laboratory reading leaked into sam's vital-signs trend point status (both {sam_status:?})"
    );
    assert_eq!(
        sam_status, "ok",
        "single visible in-range reading must be ok: {sam_trend}"
    );
    assert_eq!(
        alex_second_status, "watch",
        "two in-range readings with +57% jump for owner must be watch: {alex_trend}"
    );
    Ok(())
}

/// #452: a result judged on the general range because no pregnancy was recorded says so where it
/// is read: the observation list and both trend paths carry `assumptions: ["not_pregnant"]`, and a
/// result that assumed nothing carries no such key.
#[tokio::test]
async fn a_result_judged_assuming_no_pregnancy_says_so_in_the_list_and_the_trend() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let mut ids = Vec::new();
    for (day, assumed) in [(3, true), (4, false)] {
        let row = cited_row(
            &mut tx,
            &a,
            Some("lab_report"),
            "LabA",
            "fhir_import",
            &format!("LabA · 2026-03-{day}"),
            "assumed_q@laba",
            day,
            |o| {
                let mut basis = ownhealth_normalize::read_basis(
                    ownhealth_normalize::BoundsSource::Received,
                    Some(ownhealth_normalize::UnitInput::Display("/min")),
                    "en",
                );
                basis.assumed_not_pregnant = assumed;
                o.ref_basis = Some(basis);
            },
        )
        .await?;
        ids.push(row.id.to_string());
    }
    tx.commit().await?;
    let (s, list) = get(&a, "alex", "/profiles/alex/observations").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let items = list["items"].as_array().cloned().unwrap_or_default();
    let shown: Vec<Value> = ids
        .iter()
        .map(|id| {
            items
                .iter()
                .find(|i| i["id"].as_str() == Some(id.as_str()))
                .map_or_else(|| json!("missing"), |i| i["assumptions"].clone())
        })
        .collect();
    assert_eq!(shown, vec![json!(["not_pregnant"]), Value::Null], "{list}");
    assert_eq!(
        items.iter().filter(|i| i.get("assumptions").is_some()).count(),
        1,
        "only the assumed row carries the key: {list}"
    );
    let (s, trend) = get(
        &a,
        "alex",
        "/profiles/alex/trend?window=all&lang=en&code=assumed_q@laba",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    let points: Vec<(Value, Value)> = trend["points"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p["date"].clone(), p["assumptions"].clone()))
        .collect();
    assert_eq!(
        points,
        vec![
            (json!("2026-03-03"), json!(["not_pregnant"])),
            (json!("2026-03-04"), Value::Null),
        ],
        "{trend}"
    );
    Ok(())
}
