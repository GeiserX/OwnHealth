//! Lane I: `api/core.py` (tests/test_app.py, tests/security/test_sources_scope.py): who am I, the
//! profile list, and where a value came from.

mod lane_i;

use axum::body::Body;
use http::{Request, StatusCode};
use lane_i::{R, app, lab_document, obs};
use ownhealth_core::acceptance::Check;
use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{self, CandidateIn};
use serde_json::{Value, json};
use uuid::Uuid;

fn slugs(v: &Value) -> Vec<String> {
    v.as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p["slug"].as_str().map(String::from))
        .collect()
}

#[tokio::test]
async fn test_me_needs_a_session() -> R {
    let a = app().await?;
    let (s, v) = a.send(Request::get("/me").body(Body::empty())?).await?;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");
    assert_eq!(
        v,
        json!({"detail": {"code": "unauthenticated", "message": "Log in first."}})
    );
    Ok(())
}

#[tokio::test]
async fn test_me_profiles_and_roles() -> R {
    let a = app().await?;
    let (s, me) = a.get("alex", "/me").await?;
    assert_eq!(s, StatusCode::OK, "{me}");
    // the mockup's order: the caller, partner, children, parents
    assert_eq!(slugs(&me["profiles"]), ["alex", "sam", "lucia", "carmen"]);
    let roles: Vec<(String, String)> = me["profiles"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| {
            (
                p["slug"].as_str().unwrap_or("").into(),
                p["role"].as_str().unwrap_or("").into(),
            )
        })
        .collect();
    assert_eq!(
        roles,
        [
            ("alex", "owner"),
            ("sam", "viewer"),
            ("lucia", "guardian"),
            ("carmen", "caregiver")
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    for (i, can_manage) in [true, false, true, false].into_iter().enumerate() {
        assert_eq!(me["profiles"][i]["can_manage"], can_manage);
    }
    let lucia = &me["profiles"][2];
    assert_eq!(lucia["is_minor"], json!(true));
    assert_eq!(lucia["initials"], "LR");
    assert_eq!(me["profiles"][0]["is_self"], json!(true));
    assert_eq!(me["auth"], json!({"kind": "session"}));
    assert_eq!(me["user"]["id"], json!(a.family.user("alex")));
    assert_eq!(me["household"]["id"], json!(a.family.household_id));
    assert_eq!(me["review_open"], json!(0));
    assert_eq!(me["demo"], json!(false));
    let keys: Vec<&String> = me["profiles"][0]
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        [
            "id",
            "slug",
            "display_name",
            "initials",
            "role",
            "can_manage",
            "relationship",
            "age",
            "sex_at_birth",
            "country",
            "is_minor",
            "is_self",
            "unit_pref",
            "genome_sensitive_ui",
            "scopes",
            "own_scopes",
            "break_glass",
            "archive_intake"
        ]
    );
    let scopes = me["profiles"][0]["scopes"].as_array().cloned().unwrap_or_default();
    let mut sorted = scopes.clone();
    sorted.sort_by(|x, y| x.as_str().cmp(&y.as_str()));
    assert_eq!(scopes, sorted);

    let (_, sam) = a.get("sam", "/profiles").await?;
    let mut got = slugs(&sam);
    got.sort();
    assert_eq!(got, ["alex", "lucia", "sam"]);
    assert_eq!(slugs(&sam)[0], "sam");
    Ok(())
}

/// The review flow of test_app.py ends in a source lookup: page, status and document come back.
#[tokio::test]
async fn test_review_api_and_source_lookup() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (doc_id, boxes) = lab_document(&mut tx, &a, "alex").await?;
    let run = review::create_extraction_run(&mut tx, doc_id, "rules:test", "1", b"x", None, None).await?;
    let res = review::submit_candidate(
        &mut tx,
        run,
        &CandidateIn {
            page_no: 1,
            bbox: boxes[0],
            cells: json!({}),
            row_conf: 0.99,
            observation: obs(a.family.profile("alex"), "97", json!({})),
            effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
            checks: vec![Check::fail("loinc", "loinc_unknown")],
        },
        "rules_text",
        "matched",
        0.95,
        false,
    )
    .await?;
    tx.commit().await?;
    let item = res.review_item_id.ok_or_else(|| anyhow::anyhow!("not queued"))?;

    let (_, listed) = a.get("alex", "/review").await?;
    assert!(
        listed["items"]
            .as_array()
            .is_some_and(|i| i.iter().any(|x| x["id"] == json!(item)))
    );
    assert!(listed["open"].as_i64().unwrap_or(0) >= 1);
    let (_, me) = a.get("alex", "/me").await?;
    assert_eq!(me["review_open"], json!(1));
    let (s, out) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({"edits": null})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["status"], "accepted");
    assert_eq!(out["result_ids"].as_array().map(Vec::len), Some(1));
    let obs_id = out["result_ids"][0].as_str().unwrap_or_default().to_string();
    let src_id: String = sqlx::query_scalar("select src_id from observation where id = $1::uuid")
        .bind(&obs_id)
        .fetch_one(&a.rt.pool)
        .await?;
    let (s, src) = a.get("alex", &format!("/sources/{src_id}")).await?;
    assert_eq!(s, StatusCode::OK, "{src}");
    assert_eq!(src["location"]["page"], json!(1));
    assert_eq!(src["location"]["units"], "pt");
    assert_eq!(src["status"], "current");
    assert_eq!(src["document"]["id"], json!(doc_id));
    assert_eq!(src["text"], Value::Null);
    assert!(src["created_at"].as_str().is_some_and(|t| t.ends_with('Z')), "{src}");
    let keys: Vec<&String> = src.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    assert_eq!(
        keys,
        [
            "src_id",
            "kind",
            "label",
            "status",
            "facts",
            "document",
            "location",
            "import_ref",
            "created_at",
            "text"
        ]
    );
    assert_eq!(src["facts"][0]["table"], "observation");
    assert_eq!(src["facts"][0]["id"], json!(obs_id));

    // Sam is a viewer of Alex (read:summary only): a lab source needs read:labs, and he cannot review.
    let (s, denied) = a.get("sam", &format!("/sources/{src_id}")).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{denied}");
    assert!(!denied.to_string().contains("document"));
    let (s, _) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, v) = a.get("sam", "/sources/src_doesnotexist").await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v, json!({"detail": {"code": "unknown", "message": "Unknown source."}}));
    let actions: Vec<String> = sqlx::query_scalar("select action from audit_event where actor_id = $1")
        .bind(a.family.user("alex"))
        .fetch_all(&a.rt.pool)
        .await?;
    assert!(actions.iter().any(|x| x == "review_accept") && actions.iter().any(|x| x == "read"));
    let tools: Vec<Option<String>> =
        sqlx::query_scalar("select tool from audit_event where resource_type = 'src' and actor_id = $1")
            .bind(a.family.user("alex"))
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(tools, [Some("GET /api/sources".to_string())]);
    Ok(())
}

async fn source(a: &lane_i::App, who: &str, extra: Value) -> anyhow::Result<String> {
    let pid = a.family.profile(who);
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(pid);
    src.label = Some("LabNorte".into());
    src.actor_kind = "system".into();
    let mut c = a.conn().await?;
    let done = commit_observation(
        &mut c,
        &obs(pid, "97", extra),
        &SrcRef::New(src),
        CommitOptions::new("import"),
    )
    .await?;
    Ok(done.src_id)
}

#[tokio::test]
async fn test_viewer_cannot_resolve_lab_or_sensitive_sources() -> R {
    let a = app().await?;
    let phq9 = json!({"value_num": "12", "printed_value": "12", "value_canonical": "12", "alias_group": "phq9",
                      "loinc": "44261-6", "category": "survey", "sensitivity": ["mental_health"]});
    let lab = source(&a, "alex", json!({})).await?;
    let sensitive = source(&a, "alex", phq9.clone()).await?;
    // sam is a viewer on alex: read:summary only
    let (s, v) = a.get("sam", &format!("/sources/{lab}")).await?;
    assert_eq!(
        (s, v["detail"]["code"].clone()),
        (StatusCode::FORBIDDEN, json!("insufficient_scope")),
        "{v}"
    );
    assert_eq!(v["detail"]["message"], "This needs read:labs.");
    assert_eq!(v["detail"]["allowed"], json!([]));
    assert!(!v.to_string().contains("document"));
    let (s, v) = a.get("sam", &format!("/sources/{sensitive}")).await?;
    assert!(matches!(s, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND), "{v}");
    assert!(!v.to_string().contains("facts"));
    // a caregiver has read:vitals on carmen but not read:sensitive: the sensitive source is unknown
    let carmen = source(&a, "carmen", phq9).await?;
    let (s, v) = a.get("alex", &format!("/sources/{carmen}")).await?;
    assert_eq!(
        (s, v["detail"]["code"].clone()),
        (StatusCode::NOT_FOUND, json!("unknown")),
        "{v}"
    );
    assert_eq!(a.get("alex", &format!("/sources/{lab}")).await?.0, StatusCode::OK);
    assert_eq!(a.get("alex", &format!("/sources/{sensitive}")).await?.0, StatusCode::OK);
    // no grant at all (sam on carmen) is unknown too, never profile_not_granted
    let (s, v) = a.get("sam", &format!("/sources/{carmen}")).await?;
    assert_eq!(
        (s, v["detail"]["code"].clone()),
        (StatusCode::NOT_FOUND, json!("unknown"))
    );
    Ok(())
}

#[tokio::test]
async fn test_source_page_text_needs_documents_text_and_a_valid_flag() -> R {
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (doc_id, _) = lab_document(&mut tx, &a, "alex").await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
         values ($1, 1, 595, 842, true, 'Colesterol LDL 97 mg/dL')",
    )
    .bind(doc_id)
    .execute(&mut *tx)
    .await?;
    let pid = a.family.profile("alex");
    let mut src = SrcIn::new("document_region");
    src.profile_id = Some(pid);
    src.document_id = Some(doc_id);
    src.page_no = Some(1);
    src.bbox = Some([10.0, 20.0, 30.0, 40.0]);
    src.actor_kind = "system".into();
    let done = commit_observation(
        &mut tx,
        &obs(pid, "97", json!({})),
        &SrcRef::New(src),
        CommitOptions::new("import"),
    )
    .await?;
    tx.commit().await?;
    let (s, v) = a
        .get("alex", &format!("/sources/{}?include_text=true", done.src_id))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["text"],
        json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": "Colesterol LDL 97 mg/dL"})
    );
    assert_eq!(v["location"]["bbox"], json!([10.0, 20.0, 30.0, 40.0]));
    let (_, plain) = a.get("alex", &format!("/sources/{}", done.src_id)).await?;
    assert_eq!(plain["text"], Value::Null);
    sqlx::query(
        "update profile_grant set categories = array_remove(categories, 'read:sensitive') \
         where profile_id = $1 and user_id = $2",
    )
    .bind(pid)
    .bind(a.family.user("alex"))
    .execute(&a.rt.pool)
    .await?;
    let path = format!("/sources/{}?include_text=true", done.src_id);
    let (s, shown) = a.get("alex", &path).await?;
    assert_eq!(s, StatusCode::OK, "{shown}");
    assert_eq!(shown["text"]["text"], "Colesterol LDL 97 mg/dL", "{shown}");
    sqlx::query("update document set flags = flags || '{\"sensitive\": true}' where id = $1")
        .bind(doc_id)
        .execute(&a.rt.pool)
        .await?;
    let (s, hidden) = a.get("alex", &path).await?;
    assert_eq!(s, StatusCode::OK, "{hidden}");
    assert!(hidden["text"].is_null(), "{hidden}");
    assert_eq!(hidden["content_withheld"], "sensitive", "{hidden}");
    let (s, bad) = a
        .get("alex", &format!("/sources/{}?include_text=maybe", done.src_id))
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad["detail"][0]["type"], "bool_parsing");
    assert_eq!(bad["detail"][0]["loc"], json!(["query", "include_text"]));
    Ok(())
}

/// Alex's LDL result of 97, read from page 1 of a stored report: (document, observation, source).
async fn printed_row(a: &lane_i::App) -> anyhow::Result<(Uuid, Uuid, String)> {
    let pid = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, a, "alex").await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    let src = SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some(boxes[0]),
        label: Some("LabNorte · 2026-09-14 · p1".into()),
        ..SrcIn::new("document_region")
    };
    let row = commit_observation(
        &mut tx,
        &obs(pid, "97", json!({"document_id": doc})),
        &SrcRef::New(src),
        CommitOptions::new("import"),
    )
    .await?;
    tx.commit().await?;
    Ok((doc, row.id, row.src_id))
}

/// Alex corrects a value on the biomarker screen: (new observation, its source).
async fn edit(a: &lane_i::App, id: Uuid, value: &str, reason: &str) -> anyhow::Result<(Uuid, String)> {
    let body = json!({"name": "Colesterol LDL", "value": value, "unit": "mg/dL", "date": "2026-09-14",
                      "corrects": id, "reason": reason});
    let (s, saved) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
    anyhow::ensure!(s == StatusCode::CREATED, "{saved}");
    Ok((
        saved["id"].as_str().unwrap_or_default().parse()?,
        saved["src"].as_str().unwrap_or_default().to_string(),
    ))
}

async fn opened(a: &lane_i::App, who: &str, src: &str) -> anyhow::Result<Value> {
    let (s, v) = a.get(who, &format!("/sources/{src}")).await?;
    anyhow::ensure!(s == StatusCode::OK, "{s} {v}");
    Ok(v)
}

/// Sam helps with Alex's profile and holds only these scopes there.
async fn sam_reads(a: &lane_i::App, scopes: &[&str]) -> R {
    let done = sqlx::query(
        "update profile_grant set role = 'caregiver', categories = $3 where profile_id = $1 and user_id = $2",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .bind(scopes)
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

/// Each edit as (value before, value after, reason), oldest first.
fn edits(v: &Value) -> Vec<(String, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    v["corrections"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|c| (text(&c["from"]["value"]), text(&c["to"]["value"]), text(&c["reason"])))
        .collect()
}

fn edited(from: &str, to: &str, reason: &str) -> (String, String, String) {
    (from.into(), to.into(), reason.into())
}

#[tokio::test]
async fn a_corrected_value_keeps_the_way_to_its_printed_row() -> R {
    let a = app().await?;
    let (doc, first, printed_src) = printed_row(&a).await?;
    let (_, src) = edit(&a, first, "98", "misread").await?;
    let v = opened(&a, "alex", &src).await?;
    // the correction itself was typed by hand: its own location stays empty
    assert_eq!(v["kind"], "manual", "{v}");
    assert_eq!((&v["document"], &v["location"]), (&Value::Null, &Value::Null), "{v}");
    let original = opened(&a, "alex", &printed_src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    assert_eq!(v["printed"]["document"]["pages"], json!(1), "{v}");
    assert_eq!(v["printed"]["location"], original["location"], "{v}");
    assert_eq!(edits(&v), [edited("97", "98", "misread")], "{v}");
    assert_eq!(v["corrections"][0]["from"]["unit"], "mg/dL", "{v}");
    assert!(
        v["corrections"][0]["recorded_at"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "{v}"
    );
    // the printed row's own source has its page already, and nothing before it
    assert!(original.get("printed").is_none(), "{original}");
    assert!(original.get("corrections").is_none(), "{original}");
    Ok(())
}

#[tokio::test]
async fn a_value_corrected_twice_shows_its_printed_row_and_both_edits() -> R {
    let a = app().await?;
    let (doc, first, printed_src) = printed_row(&a).await?;
    let (second, middle_src) = edit(&a, first, "98", "misread").await?;
    let (_, src) = edit(&a, second, "99", "misread again").await?;
    let v = opened(&a, "alex", &src).await?;
    let original = opened(&a, "alex", &printed_src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    assert_eq!(v["printed"]["location"], original["location"], "{v}");
    assert_eq!(
        edits(&v),
        [edited("97", "98", "misread"), edited("98", "99", "misread again"),],
        "{v}"
    );
    // an earlier version's source tells only what came before it
    let middle = opened(&a, "alex", &middle_src).await?;
    assert_eq!(edits(&middle), [edited("97", "98", "misread")], "{middle}");
    // the read names every version it showed
    let audited: Vec<Vec<String>> =
        sqlx::query_scalar("select src_ids from audit_event where tool = 'GET /api/sources' and src_ids[1] = $1")
            .bind(&src)
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(audited, [vec![src, middle_src, printed_src]]);
    Ok(())
}

/// A re-derivation makes a new version with the source of the one it replaces. It is not an edit.
#[tokio::test]
async fn a_rederived_version_is_not_listed_as_an_edit() -> R {
    let a = app().await?;
    let (doc, first, _) = printed_row(&a).await?;
    let (second, second_src) = edit(&a, first, "98", "misread").await?;
    let again = supersede_observation(
        &mut *a.conn().await?,
        second,
        &obs(a.family.profile("alex"), "98", json!({})),
        &SrcRef::Id(second_src.clone()),
        "person",
        "rederive test",
        None,
    )
    .await?;
    let v = opened(&a, "alex", &second_src).await?;
    assert_eq!(edits(&v), [edited("97", "98", "misread")], "{v}");
    let (_, src) = edit(&a, again.id, "99", "misread again").await?;
    let v = opened(&a, "alex", &src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    assert_eq!(
        edits(&v),
        [edited("97", "98", "misread"), edited("98", "99", "misread again")],
        "{v}"
    );
    Ok(())
}

/// A value typed by hand and corrected has edits and no printed row.
#[tokio::test]
async fn a_hand_entered_value_shows_its_edits_and_no_printed_row() -> R {
    let a = app().await?;
    let pid = a.family.profile("alex");
    let typed = commit_observation(
        &mut *a.conn().await?,
        &obs(pid, "97", json!({})),
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            ..lane_i::manual_src()
        }),
        CommitOptions::new("person"),
    )
    .await?;
    let (_, src) = edit(&a, typed.id, "98", "typo").await?;
    let v = opened(&a, "alex", &src).await?;
    assert!(v.get("printed").is_none(), "{v}");
    assert_eq!(edits(&v), [edited("97", "98", "typo")], "{v}");
    Ok(())
}

/// The way to the printed row is worked out at each read, by the rule that opens the file.
#[tokio::test]
async fn the_printed_row_follows_the_readers_access_to_the_file() -> R {
    let a = app().await?;
    let (doc, first, _) = printed_row(&a).await?;
    let (_, src) = edit(&a, first, "98", "misread").await?;
    let set = async |sql: &'static str| -> R {
        sqlx::query(sql).bind(doc).execute(&a.rt.pool).await?;
        Ok(())
    };
    let shut = async |why: &str| -> R {
        let v = opened(&a, "sam", &src).await?;
        assert!(v.get("printed").is_none(), "{why}: {v}");
        assert!(!v.to_string().contains(&doc.to_string()), "{why}: {v}");
        Ok(())
    };
    sam_reads(&a, &["read:labs"]).await?;
    let v = opened(&a, "sam", &src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");

    // the file now needs a scope Sam does not hold
    set("update document set doc_type = 'discharge' where id = $1").await?;
    shut("scope").await?;
    sam_reads(&a, &["read:labs", "read:records"]).await?;
    let v = opened(&a, "sam", &src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "granted: {v}");
    sam_reads(&a, &["read:labs"]).await?;
    shut("scope withdrawn").await?;

    // the file holds sensitive results
    set("update document set doc_type = 'lab_report', flags = flags || '{\"sensitive\": true}' where id = $1").await?;
    shut("sensitive").await?;
    // a private archive file: its pages do not open, whatever else the flags say
    set("update document set flags = (flags - 'sensitive') || '{\"archive_private\": true}' where id = $1").await?;
    shut("private archive").await?;
    let v = opened(&a, "alex", &src).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    Ok(())
}

/// The way back stops at the first version the reader may not see: nothing older is told. A new version
/// keeps the labels of the one it replaces, so the last one gets none in the database here, as in a store
/// that is older than that rule or where a person took the label off.
#[tokio::test]
async fn a_version_the_reader_may_not_see_ends_the_way_back() -> R {
    let a = app().await?;
    let pid = a.family.profile("alex");
    let (doc, first, printed_src) = printed_row(&a).await?;
    let typed = || {
        SrcRef::New(SrcIn {
            profile_id: Some(pid),
            ..lane_i::manual_src()
        })
    };
    let mut c = a.conn().await?;
    let private = obs(pid, "98", json!({"sensitivity": ["reproductive"]}));
    let second = supersede_observation(&mut c, first, &private, &typed(), "person", "private edit", None).await?;
    let plain = obs(pid, "99", json!({}));
    let third = supersede_observation(&mut c, second.id, &plain, &typed(), "person", "plain edit", None).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "alter table observation disable trigger user; \
         update observation set sensitivity = '{{}}' where id = '{}'; \
         alter table observation enable trigger user;",
        third.id
    )))
    .execute(&mut *c)
    .await?;
    let labels: Vec<(Uuid, Vec<String>)> =
        sqlx::query_as("select id, sensitivity from observation where id = any($1) order by recorded_at, id")
            .bind(vec![second.id, third.id])
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(
        labels,
        [
            (second.id, vec!["reproductive".to_string()]),
            (third.id, Vec::<String>::new())
        ]
    );
    drop(c);

    sam_reads(&a, &["read:labs"]).await?;
    let v = opened(&a, "sam", &third.src_id).await?;
    for key in ["printed", "corrections"] {
        assert!(v.get(key).is_none(), "{key}: {v}");
    }
    let shown = v.to_string();
    for hidden in [doc.to_string(), printed_src, "private edit".into(), "plain edit".into()] {
        assert!(!shown.contains(&hidden), "{hidden}: {v}");
    }
    let v = opened(&a, "alex", &third.src_id).await?;
    assert_eq!(v["printed"]["document"]["id"], json!(doc), "{v}");
    assert_eq!(
        edits(&v),
        [edited("97", "98", "private edit"), edited("98", "99", "plain edit")],
        "{v}"
    );
    Ok(())
}
