//! v0.3 Insight family history: the relatives' table, its link to a relative's own profile, the REST
//! routes and the pedigree, each test on its own throwaway database as a browser session.

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
use ownhealth_core::access::{scope_set, set_grant};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::family::{self, FamilyCondition, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct App {
    db: TestDb,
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
        db,
        _dir: dir,
        rt,
        family,
    })
}

async fn send_with_secret(
    rt: Runtime,
    secret: String,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))?;
    let res = ownhealth_api::router().with_state(rt).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

async fn send(a: &App, who: &str, method: &str, uri: &str, body: Option<Value>) -> anyhow::Result<(StatusCode, Value)> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user(who), None, None, "passkey").await?;
    drop(c);
    send_with_secret(a.rt.clone(), secret, method, uri, body).await
}

fn manual(profile: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile),
        ..SrcIn::manual(None)
    })
}

fn mi_at(age: i32) -> FamilyCondition {
    FamilyCondition {
        kind: "mi".into(),
        text: None,
        code_system: None,
        code: None,
        onset_age: Some(age),
        onset_approx: false,
        ..FamilyCondition::default()
    }
}

/// Alex's mother, linked to Carmen's profile.
async fn mother(a: &App) -> anyhow::Result<Uuid> {
    let alex = a.family.profile("alex");
    let mut c = a.db.pool.acquire().await?;
    let mut m = MemberIn::new(alex, "MTH");
    m.born_year = Some(1955);
    m.conditions = vec![FamilyCondition {
        kind: "t2d".into(),
        ..mi_at(69)
    }];
    Ok(family::add(
        &mut c,
        &m,
        &manual(alex),
        "person",
        None,
        Some(a.family.profile("carmen")),
    )
    .await?
    .id)
}

async fn count(a: &App, sql: &str, id: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&a.db.pool)
        .await?)
}

#[tokio::test]
async fn deleting_a_linked_relative_keeps_the_member_row_without_its_link() -> R {
    let a = app().await?;
    let member = mother(&a).await?;
    let mut tx = a.db.pool.begin().await?;
    // a SET NULL column on the immutable row would raise 23514 here (the 1051 trap)
    ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("carmen")).await?;
    tx.commit().await?;
    let mut c = a.db.pool.acquire().await?;
    let m = family::get(&mut c, member).await?.expect("the member row stays");
    assert_eq!((m.status.as_str(), m.linked_profile_id), ("current", None));
    assert_eq!(m.conditions.0[0].kind, "t2d");
    Ok(())
}

#[tokio::test]
async fn deleting_a_profile_removes_its_relatives_and_their_links() -> R {
    let a = app().await?;
    let member = mother(&a).await?;
    let alex = a.family.profile("alex");
    // a second version, so the delete also meets a supersedes chain
    let mut c = a.db.pool.acquire().await?;
    let mut m = MemberIn::new(alex, "MTH");
    m.born_year = Some(1954);
    let v2 = family::supersede(
        &mut c,
        member,
        &m,
        &manual(alex),
        "person",
        "year",
        family::LinkChange::Keep,
    )
    .await?;
    assert_eq!(
        family::linked_profile(&mut c, v2.id).await?,
        Some(a.family.profile("carmen"))
    );
    drop(c);
    let mut tx = a.db.pool.begin().await?;
    let gone = ownhealth_auth::household::delete_profile(&mut tx, alex).await?;
    tx.commit().await?;
    assert!(
        gone.rows.iter().any(|(t, n)| t == "family_member" && *n == 2),
        "{:?}",
        gone.rows
    );
    assert_eq!(
        count(&a, "select count(*) from family_member where profile_id = $1", alex).await?,
        0
    );
    let links = count(
        &a,
        "select count(*) from family_member_link where linked_profile_id = $1",
        a.family.profile("carmen"),
    )
    .await?;
    assert_eq!(links, 0);
    Ok(())
}

#[tokio::test]
async fn add_list_correct_and_retract_a_relative() -> R {
    let a = app().await?;
    let body = json!({
        "relationship": "FTH", "deceased": true, "death_age": 64,
        "conditions": [{"kind": "mi", "onset_age": 52}],
    });
    let (s, father) = send(&a, "alex", "POST", "/profiles/alex/family", Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{father}");
    assert_eq!(father["sex_at_birth"], "male");
    assert_eq!(father["conditions"][0]["code"], "22298006");
    assert!(father["src"].as_str().is_some_and(|s| s.starts_with("src_")));
    let fid = father["id"].as_str().unwrap_or_default().to_string();

    let (s, mom) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MTH", "linked_profile": "carmen"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{mom}");
    assert_eq!(
        (&mom["name"], &mom["linked_profile"]["slug"]),
        (&json!("Carmen Ortega"), &json!("carmen"))
    );
    // the same profile cannot stand for two relatives, nor for the profile itself
    let (s, _) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "SIS", "linked_profile": "carmen"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, _) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "BRO", "linked_profile": "alex"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, e) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "XYZ"})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
    let (s, e) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "SIS", "conditions": [{"kind": "other"}]})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{e}");

    // a new version keeps the link when the body does not name it
    let mid = mom["id"].as_str().unwrap_or_default().to_string();
    let (s, mom2) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{mid}"),
        Some(json!({"relationship": "MTH", "conditions": [{"kind": "t2d", "onset_age": 69}]})),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{mom2}");
    assert_eq!(
        (&mom2["supersedes"], &mom2["linked_profile"]["slug"]),
        (&json!(mid), &json!("carmen"))
    );
    // and the old version is no longer current
    let (s, _) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{mid}"),
        Some(json!({"relationship": "MTH"})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, out) = send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/{fid}?reason=entered%20twice"),
        None,
    )
    .await?;
    assert_eq!((s, &out["status"]), (StatusCode::OK, &json!("retracted")));
    let (_, list) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    let rels: Vec<&Value> = list["items"]
        .as_array()
        .map(|v| v.iter().map(|i| &i["relationship"]).collect())
        .unwrap_or_default();
    assert_eq!(rels, vec![&json!("MTH")]);
    assert!(
        list["catalog"]["relationships"]
            .as_array()
            .is_some_and(|r| r.len() > 20)
    );
    // nothing of this enters the state body
    let (_, status) = send(&a, "alex", "GET", "/profiles/alex/status", None).await?;
    assert!(!status.to_string().contains("FamilyMemberHistory") && !status.to_string().contains("\"MTH\""));
    Ok(())
}

#[tokio::test]
async fn a_caller_who_cannot_read_the_linked_profile_sees_no_name_and_no_conditions() -> R {
    let a = app().await?;
    let member = mother(&a).await?;
    // Sam reads Alex's records, but has no grant on Carmen's profile
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    let (s, ped) = send(&a, "sam", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(s, StatusCode::OK, "{ped}");
    let node = &ped["nodes"][0];
    assert_eq!(
        (&node["relationship"], &node["masked"], &node["name"]),
        (&json!("MTH"), &json!(true), &Value::Null)
    );
    assert_eq!(node["conditions"], json!([]));
    // The random source ID can contain t2d even when the condition is masked.
    let pedigree_json = ped.to_string();
    assert!(
        !pedigree_json.contains("Carmen") && !pedigree_json.contains("\"t2d\""),
        "{ped}"
    );
    let (s, list) = send(&a, "sam", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(!list["items"].to_string().contains("Carmen") && list["items"][0]["born_year"].is_null());
    // and cannot change it
    let (s, _) = send(
        &a,
        "sam",
        "PUT",
        &format!("/profiles/alex/family/{member}"),
        Some(json!({"relationship": "MTH"})),
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Alex, Carmen's caregiver, sees her
    let (_, ped) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(
        (&ped["nodes"][0]["name"], &ped["nodes"][0]["masked"]),
        (&json!("Carmen Ortega"), &json!(false))
    );
    assert_eq!(ped["nodes"][0]["conditions"][0]["kind"], "t2d");
    assert_eq!(ped["profile"]["name"], "Alex Rivera");
    // a viewer (read:summary only) cannot read the pedigree at all
    let mut c = a.db.pool.acquire().await?;
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "viewer",
        None,
        None,
        None,
    )
    .await?;
    drop(c);
    let (s, _) = send(&a, "sam", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn a_writer_who_cannot_read_the_linked_profile_can_still_unlink_or_remove_the_relative() -> R {
    let a = app().await?;
    let member = mother(&a).await?;
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records", "read:sensitive"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    // unlinking is a new version with only what the writer sends: nothing of the old one shows
    let (s, out) = send(
        &a,
        "sam",
        "PUT",
        &format!("/profiles/alex/family/{member}"),
        Some(json!({"relationship": "MTH", "linked_profile": null})),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(
        (&out["linked"], &out["masked"], &out["born_year"], &out["conditions"]),
        (&json!(false), &json!(false), &Value::Null, &json!([]))
    );
    // a masked row can be removed outright
    let other = mother(&a).await?;
    let (s, out) = send(&a, "sam", "DELETE", &format!("/profiles/alex/family/{other}"), None).await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(out["status"], "retracted");
    Ok(())
}

#[tokio::test]
async fn a_sensitive_relative_is_hidden_without_read_sensitive() -> R {
    let a = app().await?;
    let (s, row) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "BRO", "sensitivity": ["mental_health"], "conditions": [{"kind": "other", "text": "a synthetic note"}]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{row}");
    let (_, own) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(own["nodes"].as_array().map(Vec::len), Some(1));
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    let (_, ped) = send(&a, "sam", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(ped["nodes"], json!([]));
    let (_, list) = send(&a, "sam", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(list["items"], json!([]));
    let id = row["id"].as_str().unwrap_or_default();
    let (s, _) = send(
        &a,
        "sam",
        "PUT",
        &format!("/profiles/alex/family/{id}"),
        Some(json!({"relationship": "BRO"})),
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = send(&a, "sam", "DELETE", &format!("/profiles/alex/family/{id}"), None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn the_family_names_pass_the_wording_lint() -> R {
    let cat = family::catalog()?;
    let v = serde_json::to_value(cat)?;
    assert_eq!(ownhealth_rules::wording::lint(&v, &[]), Vec::<(String, String)>::new());
    // the lint itself fires on advice (the control)
    assert!(!ownhealth_rules::wording::lint(&json!({"es": "Debe hacerse una prueba"}), &[]).is_empty());
    Ok(())
}

/// The pedigree is read from one snapshot, and its audit row is written after the read, in a READ
/// COMMITTED transaction of its own (the audit chain links rows only from one). The row must still
/// carry the time the read began: here the read stalls on a lock while a relative is added, and the
/// drawing, which leaves that relative out, must not be logged as later than the addition.
#[tokio::test]
async fn the_pedigree_audit_row_carries_the_time_the_read_began() -> R {
    let a = app().await?;
    mother(&a).await?;
    let pool = a.db.pool.clone();
    let clock = || sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("select clock_timestamp()").fetch_one(&pool);
    let sent_at = clock().await?;
    let mut lock = pool.begin().await?;
    sqlx::query("lock table family_member_link in access exclusive mode")
        .execute(&mut *lock)
        .await?;
    let meanwhile = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !sqlx::query_scalar::<_, bool>(
            "select exists (select 1 from pg_locks where relation = 'family_member_link'::regclass and not granted)",
        )
        .fetch_one(&pool)
        .await?
        {
            anyhow::ensure!(std::time::Instant::now() < deadline, "the pedigree never waited");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let stalled_at = clock().await?;
        // Alex's father is added (no link, so the lock does not hold it up) while the pedigree waits
        let alex = a.family.profile("alex");
        let mut tx = pool.begin().await?;
        family::add(
            &mut tx,
            &MemberIn::new(alex, "FTH"),
            &manual(alex),
            "person",
            None,
            None,
        )
        .await?;
        let added_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
        tx.commit().await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        lock.rollback().await?;
        anyhow::Ok((stalled_at, added_at))
    };
    let (asked, held) = tokio::join!(send(&a, "alex", "GET", "/profiles/alex/pedigree", None), meanwhile);
    let (stalled_at, added_at) = held?;
    let (s, ped) = asked?;
    assert_eq!(s, StatusCode::OK, "{ped}");
    assert_eq!(
        ped["nodes"].as_array().map(Vec::len),
        Some(1),
        "the drawing holds the state from when the read began"
    );
    let at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "select ts from audit_event where tool = 'family' and action = 'read' and profile_id = $1 \
         order by id desc limit 1",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&pool)
    .await?;
    assert!(
        sent_at <= at && at < stalled_at && at < added_at,
        "stamped at the read: {sent_at} <= {at} < {stalled_at} (stall), {added_at} (relative added)"
    );
    // the next read shows the father
    let (_, ped) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(ped["nodes"].as_array().map(Vec::len), Some(2));
    Ok(())
}

#[tokio::test]
async fn parent_edges_derive_deeper_ancestors_reject_cycles_and_hide_sensitive_branches() -> anyhow::Result<()> {
    let a = app().await?;
    // 1. Add paternal grandfather (flat catalog -2, degree 2, paternal) and great-grandparent (PRN).
    let (s, pgpa) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PGRFTH", "display_name": "Mateo"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{pgpa}");
    let pgpa_id = pgpa["id"].as_str().expect("present").to_string();

    let (s, ggpa) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Esteban", "sex_at_birth": "male"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{ggpa}");
    let ggpa_id = ggpa["id"].as_str().expect("present").to_string();

    let (s, gggpa) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Aurelio", "sex_at_birth": "male"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{gggpa}");
    let gggpa_id = gggpa["id"].as_str().expect("present").to_string();

    // Without edges, flat pedigree keeps exact catalog generation/union.
    let (s, ped_flat) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(s, StatusCode::OK);
    let pgpa_flat = ped_flat["nodes"]
        .as_array()
        .expect("present")
        .iter()
        .find(|n| n["id"] == pgpa_id)
        .expect("present");
    assert_eq!(pgpa_flat["generation"], -2);
    assert_eq!(pgpa_flat["union"], "pgp");
    assert_eq!(ped_flat["edges"], json!([]));

    // 2. Link ggpa -> pgpa and gggpa -> ggpa via parent_of edges.
    let (s, e1) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggpa_id, "to_id": pgpa_id, "relationship": "parent_of"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e1}");
    let e1_id = e1["id"].as_str().expect("present").to_string();

    let (s, e2) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": gggpa_id, "to_id": ggpa_id, "relationship": "parent_of"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{e2}");

    // Self-edge and cycle are rejected with 422.
    let (s, _) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": pgpa_id, "to_id": pgpa_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    let (s, _) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": pgpa_id, "to_id": gggpa_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

    // Pedigree derives generation -3 / -4, degree 3 / 4, side paternal, and returns edges.
    let (s, ped) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(s, StatusCode::OK, "{ped}");
    let nodes = ped["nodes"].as_array().expect("present");
    let ggpa_node = nodes.iter().find(|n| n["id"] == ggpa_id).expect("present");
    let gggpa_node = nodes.iter().find(|n| n["id"] == gggpa_id).expect("present");
    assert_eq!(
        (
            ggpa_node["generation"].as_i64(),
            ggpa_node["degree"].as_i64(),
            ggpa_node["side"].as_str()
        ),
        (Some(-3), Some(3), Some("paternal"))
    );
    assert_eq!(
        (
            gggpa_node["generation"].as_i64(),
            gggpa_node["degree"].as_i64(),
            gggpa_node["side"].as_str()
        ),
        (Some(-4), Some(4), Some("paternal"))
    );
    assert_eq!(ped["edges"].as_array().map(Vec::len), Some(2));

    // 3. Superseding ggpa re-points its edges to the new member ID.
    let (s, ggpa_v2) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{ggpa_id}"),
        Some(
            json!({"relationship": "PRN", "display_name": "Esteban Rivera", "sex_at_birth": "male", "born_year": 1910}),
        ),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{ggpa_v2}");
    let ggpa_v2_id = ggpa_v2["id"].as_str().expect("present").to_string();
    assert_ne!(ggpa_v2_id, ggpa_id);
    let (s, edges_res) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(s, StatusCode::OK);
    let edge_items = edges_res["edges"].as_array().expect("present");
    assert_eq!(edge_items.len(), 2);
    assert!(
        edge_items
            .iter()
            .any(|e| e["from_id"] == ggpa_v2_id && e["to_id"] == pgpa_id)
    );
    assert!(
        edge_items
            .iter()
            .any(|e| e["from_id"] == gggpa_id && e["to_id"] == ggpa_v2_id)
    );

    // 4. Hidden-branch isolation: a sensitive maternal grandmother linked to a great-grandmother
    // does not leak maternal/-3 to Sam (who has viewer without read:sensitive on Alex).
    let (s, mgma) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MGRMTH", "display_name": "Clara", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{mgma}");
    let mgma_id = mgma["id"].as_str().expect("present").to_string();

    let (s, mggma) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Rosa", "sex_at_birth": "female"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{mggma}");
    let mggma_id = mggma["id"].as_str().expect("present").to_string();

    let (s, _) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": mggma_id, "to_id": mgma_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED);

    // Alex (with read:sensitive) sees Rosa at generation -3, maternal.
    let (_, ped_alex) = send(&a, "alex", "GET", "/profiles/alex/pedigree", None).await?;
    let rosa_alex = ped_alex["nodes"]
        .as_array()
        .expect("present")
        .iter()
        .find(|n| n["id"] == mggma_id)
        .expect("present");
    assert_eq!(
        (rosa_alex["generation"].as_i64(), rosa_alex["side"].as_str()),
        (Some(-3), Some("maternal"))
    );

    // Sam (viewer with read:records but without read:sensitive on Alex) does not see Clara, does not see the edge, and sees Rosa unlinked (own, -1).
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "viewer",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    let (s, ped_sam) = send(&a, "sam", "GET", "/profiles/alex/pedigree", None).await?;
    assert_eq!(s, StatusCode::OK, "{ped_sam}");
    assert!(
        !ped_sam["nodes"]
            .as_array()
            .expect("present")
            .iter()
            .any(|n| n["id"] == mgma_id)
    );
    assert!(
        !ped_sam["edges"]
            .as_array()
            .expect("present")
            .iter()
            .any(|e| e["to_id"] == mgma_id)
    );
    let rosa_sam = ped_sam["nodes"]
        .as_array()
        .expect("present")
        .iter()
        .find(|n| n["id"] == mggma_id)
        .expect("present");
    assert_eq!(
        (rosa_sam["generation"].as_i64(), rosa_sam["side"].as_str()),
        (Some(-1), Some("own"))
    );

    // 5. Retracting an edge works and leaves the relatives intact.
    let current_e1 = edge_items
        .iter()
        .find(|e| e["from_id"] == ggpa_v2_id && e["to_id"] == pgpa_id)
        .expect("present")["id"]
        .as_str()
        .expect("present");
    assert_ne!(current_e1, e1_id);
    let (s, r) = send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/edges/{current_e1}?reason=wrong_branch"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["status"], "retracted");
    Ok(())
}

#[tokio::test]
async fn restricted_writer_gets_identical_403_with_or_without_sensitive_relatives() -> R {
    let a = app().await?;
    // Create two non-sensitive relatives and an edge between them as Alex (owner).
    let (s, gp) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PGRFTH", "display_name": "Mateo"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{gp}");
    let gp_id = gp["id"].as_str().expect("present").to_string();

    let (s, ggp) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Diego", "sex_at_birth": "male"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{ggp}");
    let ggp_id = ggp["id"].as_str().expect("present").to_string();

    let (s, edge) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggp_id, "to_id": gp_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edge}");
    let edge_id = edge["id"].as_str().expect("present").to_string();

    // Grant Sam caregiver write access without read:sensitive.
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);

    // Before any sensitive relative exists: POST and PUT return 403.
    let (s_add_before, body_add_before) = send(
        &a,
        "sam",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": gp_id, "to_id": null})),
    )
    .await?;
    assert_eq!(s_add_before, StatusCode::FORBIDDEN, "{body_add_before}");

    let (s_put_before, body_put_before) = send(
        &a,
        "sam",
        "PUT",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        Some(json!({"from_id": ggp_id, "to_id": gp_id})),
    )
    .await?;
    assert_eq!(s_put_before, StatusCode::FORBIDDEN, "{body_put_before}");

    let (s_del_before, body_del_before) = send(
        &a,
        "sam",
        "DELETE",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        None,
    )
    .await?;
    assert_eq!(s_del_before, StatusCode::FORBIDDEN, "{body_del_before}");

    // Add a sensitive relative as Alex.
    let (s, sens) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MGRMTH", "display_name": "Elena", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sens}");

    // After a sensitive relative exists: status and body must be byte-for-byte identical.
    let (s_add_after, body_add_after) = send(
        &a,
        "sam",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": gp_id, "to_id": null})),
    )
    .await?;
    assert_eq!(s_add_after, s_add_before);
    assert_eq!(body_add_after, body_add_before);

    let (s_put_after, body_put_after) = send(
        &a,
        "sam",
        "PUT",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        Some(json!({"from_id": ggp_id, "to_id": gp_id})),
    )
    .await?;
    assert_eq!(s_put_after, s_put_before);
    assert_eq!(body_put_after, body_put_before);

    let (s_del_after, body_del_after) = send(
        &a,
        "sam",
        "DELETE",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        None,
    )
    .await?;
    assert_eq!(s_del_after, s_del_before);
    assert_eq!(body_del_after, body_del_before);

    // The edge must remain intact after the refused DELETE attempts.
    let (s_list, fam) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(s_list, StatusCode::OK, "{fam}");
    assert!(
        fam["edges"]
            .as_array()
            .expect("edges")
            .iter()
            .any(|e| e["id"] == edge_id),
        "edge {edge_id} must not be retracted by caregiver without read:sensitive"
    );
    Ok(())
}

async fn wait_for_profile_lock_wait(pool: &sqlx::PgPool, blocker_pid: i32) -> R {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity              where wait_event_type = 'Lock'                and $1 = any(pg_blocking_pids(pid))                and query ilike '%from profile where id =%'",
        )
        .bind(blocker_pid)
        .fetch_one(pool)
        .await?;
        if blocked > 0 {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for profile lock wait behind pid {blocker_pid}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn add_edge_serializes_behind_profile_lock_before_checks() -> R {
    let a = app().await?;
    let (s, gp) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PGRFTH", "display_name": "Mateo"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{gp}");
    let gp_id = gp["id"].as_str().expect("present").to_string();

    let (s, ggp) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Diego", "sex_at_birth": "male"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{ggp}");
    let ggp_id = ggp["id"].as_str().expect("present").to_string();

    // Create the session before acquiring the profile lock so the spawned requests only run the route.
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    // Hold the profile row lock in another transaction while POST /family/edges runs.
    let mut lock_tx = a.db.pool.begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock_tx)
        .await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(a.family.profile("alex"))
        .execute(&mut *lock_tx)
        .await?;

    let req_task = tokio::spawn(send_with_secret(
        a.rt.clone(),
        secret.clone(),
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggp_id, "to_id": gp_id})),
    ));

    // Observe the request's profile-lock query actively blocked by lock_tx before releasing.
    wait_for_profile_lock_wait(&a.db.pool, blocker_pid).await?;
    assert!(
        !req_task.is_finished(),
        "add_edge must remain blocked while lock is held"
    );

    // Releasing the lock lets add_edge complete cleanly.
    lock_tx.commit().await?;
    let (s, created) = req_task.await??;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let edge_id = created["id"].as_str().expect("present").to_string();

    // A request with a missing endpoint must also wait on the profile lock before route checks run,
    // distinguishing the early route lock from the later lock inside family::add_edge.
    let mut lock_tx2 = a.db.pool.begin().await?;
    let blocker_pid2: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock_tx2)
        .await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(a.family.profile("alex"))
        .execute(&mut *lock_tx2)
        .await?;

    let missing_id = Uuid::new_v4().to_string();
    let missing_task = tokio::spawn(send_with_secret(
        a.rt.clone(),
        secret.clone(),
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggp_id, "to_id": missing_id})),
    ));

    wait_for_profile_lock_wait(&a.db.pool, blocker_pid2).await?;
    assert!(
        !missing_task.is_finished(),
        "missing-endpoint add_edge must wait for the profile lock before returning 404"
    );

    lock_tx2.commit().await?;
    let (s_missing, body_missing) = missing_task.await??;
    assert_eq!(s_missing, StatusCode::NOT_FOUND, "{body_missing}");

    // PUT with a well-formed missing endpoint also returns 404, while malformed UUIDs remain 422.
    let (s_put_missing, body_put_missing) = send_with_secret(
        a.rt.clone(),
        secret.clone(),
        "PUT",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        Some(json!({"from_id": ggp_id, "to_id": missing_id})),
    )
    .await?;
    assert_eq!(s_put_missing, StatusCode::NOT_FOUND, "{body_put_missing}");

    let (s_bad_uuid, body_bad_uuid) = send_with_secret(
        a.rt.clone(),
        secret,
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggp_id, "to_id": "not-a-uuid"})),
    )
    .await?;
    assert_eq!(s_bad_uuid, StatusCode::UNPROCESSABLE_ENTITY, "{body_bad_uuid}");
    Ok(())
}

#[tokio::test]
async fn editable_edge_maps_inaccessible_endpoints_to_404_and_propagates_db_errors() -> R {
    let a = app().await?;
    let (s, sens) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MGRMTH", "display_name": "Elena", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sens}");
    let sens_id = sens["id"].as_str().expect("present").to_string();

    let (s, ggm) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Rosa", "sex_at_birth": "female"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{ggm}");
    let ggm_id = ggm["id"].as_str().expect("present").to_string();

    let (s, edge) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": ggm_id, "to_id": sens_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edge}");
    let edge_id = edge["id"].as_str().expect("present").to_string();

    // A caregiver without read:sensitive is refused uniformly with 403 before edge lookup.
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);

    let (s, body) = send(
        &a,
        "sam",
        "DELETE",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");

    // An authorized caller deleting a nonexistent edge gets 404 from editable_edge.
    let missing_edge = Uuid::new_v4();
    let (s, body) = send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/edges/{missing_edge}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{body}");

    // Induce a real database failure on the endpoint query (family_member) after family_edge lookup succeeds.
    sqlx::query("alter table family_member drop column sensitivity cascade")
        .execute(&a.db.pool)
        .await?;

    let (s, body) = send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/edges/{edge_id}"),
        None,
    )
    .await?;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    Ok(())
}

#[tokio::test]
async fn retract_member_requires_read_sensitive_without_revealing_hidden_links() -> R {
    let a = app().await?;
    let (s, linked_member) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "PRN", "display_name": "Mateo", "sex_at_birth": "male"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{linked_member}");
    let linked_id = linked_member["id"].as_str().expect("present").to_string();

    let (s, unlinked_member) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "BRO", "display_name": "Tomas"})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{unlinked_member}");
    let unlinked_id = unlinked_member["id"].as_str().expect("present").to_string();

    let (s, sens) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship": "MGRMTH", "display_name": "Elena", "sensitivity": ["mental_health"]})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{sens}");
    let sens_id = sens["id"].as_str().expect("present").to_string();

    let (s, edge) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family/edges",
        Some(json!({"from_id": linked_id, "to_id": sens_id})),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{edge}");
    let edge_id = edge["id"].as_str().expect("present").to_string();

    // Caregiver without read:sensitive gets the same 403 whether the member has hidden links or none.
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("alex"),
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);

    let (s_with_link, body_with_link) =
        send(&a, "sam", "DELETE", &format!("/profiles/alex/family/{linked_id}"), None).await?;
    let (s_without_link, body_without_link) = send(
        &a,
        "sam",
        "DELETE",
        &format!("/profiles/alex/family/{unlinked_id}"),
        None,
    )
    .await?;
    assert_eq!(s_with_link, StatusCode::FORBIDDEN, "{body_with_link}");
    assert_eq!(s_without_link, s_with_link);
    assert_eq!(body_without_link, body_with_link);

    // Neither the member nor its hidden parent link was retracted.
    let (s_list, fam) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(s_list, StatusCode::OK, "{fam}");
    assert!(
        fam["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|m| m["id"] == linked_id),
        "linked member must stay current after refused retract"
    );
    assert!(
        fam["edges"]
            .as_array()
            .expect("edges")
            .iter()
            .any(|e| e["id"] == edge_id),
        "hidden edge must stay current after refused retract"
    );

    // Owner (with read:sensitive) atomically retracts both the member and its parent link.
    let (s_ok, out) = send(
        &a,
        "alex",
        "DELETE",
        &format!("/profiles/alex/family/{linked_id}?reason=cleanup"),
        None,
    )
    .await?;
    assert_eq!(s_ok, StatusCode::OK, "{out}");
    let (s_after, fam_after) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(s_after, StatusCode::OK, "{fam_after}");
    assert!(
        !fam_after["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|m| m["id"] == linked_id),
        "retracted member must leave current list"
    );
    assert!(
        !fam_after["edges"]
            .as_array()
            .expect("edges")
            .iter()
            .any(|e| e["id"] == edge_id),
        "incident parent link must be retracted atomically with the member"
    );
    Ok(())
}

#[tokio::test]
async fn family_documents_hide_existing_sensitive_attachments() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uri = "/profiles/alex/family";
    let body = json!({
        "relationship": "GGRPRN",
        "display_name": "Iria Fernfield",
        "born_date": "1874-03-01",
        "born_precision": "day",
        "born_place": "Brindle Fen",
        "death_date": "1943-02-11",
        "death_place": "Thimble Reach",
        "notes": "Registry request logged.",
        "conditions": [{"kind": "mi", "contributed_to_death": true, "source_note": "Fernfield Registry, reference FF-21."}]
    });
    let (status, member) = send(&a, "alex", "POST", uri, Some(body.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{member}");
    assert_eq!(member["born_year"], 1874);
    assert_eq!(member["death_age"], 68);
    assert_eq!(member["death_precision"], "day");
    assert_eq!(member["deceased"], true);
    assert_eq!(member["conditions"][0]["contributed_to_death"], true);
    let member_id: Uuid = member["id"].as_str().expect("created member id").parse()?;
    let update = format!("{uri}/{member_id}");

    let bytes = b"Fernfield synthetic certificate fixture";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?;
    let mut c = a.db.pool.acquire().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("fernfield-certificate.pdf"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(pid),
                &sha,
                "application/pdf",
                bytes.len() as i64,
            )
        },
    )
    .await?
    .id;
    sqlx::query("update document set flags = jsonb_build_object('sensitive', true) where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    set_grant(
        &mut c,
        a.family.user("sam"),
        pid,
        "caregiver",
        Some(&scope_set(["read:summary", "read:records"])),
        None,
        None,
    )
    .await?;
    drop(c);

    let (_, before) = send(&a, "sam", "GET", uri, None).await?;
    let mut attach = body.clone();
    attach["attach_document_ids"] = json!([doc]);
    let blocked_before = send(&a, "sam", "PUT", &update, Some(attach.clone())).await?;
    assert_eq!(blocked_before.0, StatusCode::NOT_FOUND, "{blocked_before:?}");

    sqlx::query("insert into family_member_document values ($1, $2)")
        .bind(member_id)
        .bind(doc)
        .execute(&a.db.pool)
        .await?;
    let (_, after) = send(&a, "sam", "GET", uri, None).await?;
    assert_eq!(before, after);
    assert_eq!(after["items"][0]["documents"], json!([]));
    let blocked_after = send(&a, "sam", "PUT", &update, Some(attach)).await?;
    assert_eq!(blocked_before, blocked_after);

    let picker = format!("{uri}/documents?q=fernfield");
    let (status, hidden) = send(&a, "sam", "GET", &picker, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hidden["items"], json!([]));
    let (_, visible) = send(&a, "alex", "GET", &picker, None).await?;
    assert_eq!(visible["items"][0]["id"], json!(doc));

    for (actor, ids) in [("alex", vec![doc.to_string()]), ("sam", vec![])] {
        let audited: Vec<Vec<String>> = sqlx::query_scalar(
            "select resource_ids from audit_event where profile_id = $1 and actor_id = $2
             and action = 'read' and tool = 'family' and resource_type = 'document' order by id",
        )
        .bind(pid)
        .bind(a.family.user(actor))
        .fetch_all(&a.db.pool)
        .await?;
        assert_eq!(audited, vec![ids]);
    }

    let mut promotion = body.clone();
    promotion["shared"] = json!(true);
    let (status, refused) = send(&a, "alex", "PUT", &update, Some(promotion.clone())).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["detail"]["code"], "invalid");
    assert_eq!(
        refused["detail"]["message"],
        "Detach this relative's profile documents before making them shared."
    );
    let (status, refused) = send(&a, "sam", "PUT", &update, Some(promotion.clone())).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(
        refused["detail"],
        json!({
            "code": "invalid",
            "message": "Only the profile owner can resolve this promotion request."
        })
    );

    promotion["detach_document_ids"] = json!([doc]);
    let (status, refused) = send(&a, "alex", "PUT", &update, Some(promotion)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["detail"]["code"], "bad_input");
    assert_eq!(
        refused["detail"]["message"],
        "Detach the documents in a separate request, then make this relative shared."
    );

    // Correcting a readable relative must carry forward their invisible attachments.
    let mut corrected = body;
    corrected["notes"] = json!("Receipt filed.");
    let (status, changed) = send(&a, "sam", "PUT", &update, Some(corrected)).await?;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["documents"], json!([]));
    let (_, owner) = send(&a, "alex", "GET", uri, None).await?;
    assert_eq!(owner["items"][0]["id"], changed["id"]);
    assert_eq!(owner["items"][0]["documents"][0]["id"], json!(doc));
    let mut c = a.db.pool.acquire().await?;
    set_grant(
        &mut c,
        a.family.user("sam"),
        pid,
        "caregiver",
        Some(&scope_set(["read:summary"])),
        None,
        None,
    )
    .await?;
    drop(c);
    let changed_id = changed["id"].as_str().expect("successor id");
    let (status, writer) = send(
        &a,
        "sam",
        "PUT",
        &format!("{uri}/{changed_id}"),
        Some(json!({"relationship": "GGRPRN"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{writer}");
    for key in [
        "born_year",
        "born_date",
        "born_place",
        "death_date",
        "death_place",
        "death_age",
        "notes",
    ] {
        assert!(writer[key].is_null(), "{key}");
    }
    assert_eq!(writer["documents"], json!([]));
    let (_, owner) = send(&a, "alex", "GET", uri, None).await?;
    assert_eq!(owner["items"][0]["notes"], "Receipt filed.");
    assert_eq!(owner["items"][0]["documents"][0]["id"], json!(doc));

    let audit_ids: Vec<String> =
        sqlx::query_scalar("select unnest(resource_ids) from audit_event where actor_id = $1 and tool = 'family'")
            .bind(a.family.user("sam"))
            .fetch_all(&a.db.pool)
            .await?;
    assert!(!audit_ids.contains(&doc.to_string()));
    Ok(())
}

#[tokio::test]
async fn a_moved_attachment_no_longer_blocks_promotion() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let_alex_import_for_sam(&a).await?;
    let bytes = b"Synthetic family register fixture";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
    let doc = create_document(
        &mut *a.db.pool.acquire().await?,
        &NewDocument::upload(
            a.family.household_id,
            Some(alex),
            &sha,
            "application/pdf",
            bytes.len() as i64,
        ),
    )
    .await?
    .id;
    let uri = "/profiles/alex/family";
    let (status, member) = send(
        &a,
        "alex",
        "POST",
        uri,
        Some(json!({"relationship": "GGRFTH", "deceased": true, "attach_document_ids": [doc]})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{member}");
    assert_eq!(member["documents"][0]["id"], json!(doc));
    let original: Uuid = serde_json::from_value(member["id"].clone())?;
    let update = format!("{uri}/{original}");
    let promotion = json!({"relationship": "GGRFTH", "deceased": true, "shared": true});
    let (status, refused) = send(&a, "alex", "PUT", &update, Some(promotion.clone())).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    let (status, moved) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": "sam"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let owner: Uuid = sqlx::query_scalar(
        "select d.profile_id from family_member_document l join document d on d.id = l.document_id
         where l.family_member_id = $1 and d.id = $2",
    )
    .bind(original)
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(owner, a.family.profile("sam"));

    let (status, shared) = send(&a, "alex", "PUT", &update, Some(promotion)).await?;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["shared"], true, "{shared}");
    assert_eq!(shared["documents"], json!([]));
    Ok(())
}

#[tokio::test]
async fn shared_ancestor_download_and_corrections_follow_the_descendant_link_and_editor_acl() -> R {
    use ownhealth_core::blobs::BlobOwner;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let doc = Uuid::new_v4();
    let bytes = b"Thimble Reach fictional certificate TR-9";
    let sha =
        a.rt.blobs
            .put_async(BlobOwner::Pending(doc), std::io::Cursor::new(bytes))
            .await?
            .0;
    sqlx::query(
        "insert into family_ancestor_document
            (id, staged_profile_id, uploaded_by, blob_sha256, filename, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), 'thimble-reach.pdf', 'application/octet-stream', $5)",
    )
    .bind(doc)
    .bind(pid)
    .bind(a.family.user("alex"))
    .bind(sha)
    .bind(bytes.len() as i64)
    .execute(&a.db.pool)
    .await?;

    let mut c = a.db.pool.acquire().await?;
    let aged = sqlx::query("update pending_key set created_at = now() - interval '2 days' where item_id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    assert_eq!(aged.rows_affected(), 1);
    assert_eq!(a.rt.blobs.sweep_unkeyed(&mut c).await?, 0);
    drop(c);

    let (_, before) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let body = json!({
        "relationship": "GGRFTH", "shared": true, "display_name": "Ansel Valegrove",
        "born_date": "1879-03", "death_date": "1948",
        "conditions": [{"kind": "mi", "contributed_to_death": true, "source_note": "Registry TR-9"}],
        "attach_document_ids": [doc], "notes": "First recorded source."
    });
    let (status, created) = send(&a, "alex", "POST", "/profiles/alex/family", Some(body)).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["shared"], true);
    assert_eq!(created["documents"][0]["id"], json!(doc));
    let id = created["id"].as_str().expect("created link id");
    assert_eq!(send(&a, "sam", "GET", "/profiles/sam/family", None).await?.1, before);
    let foreign_file = format!("/profiles/sam/family/{id}/documents/{doc}");
    let unrelated = send(&a, "sam", "GET", &foreign_file, None).await?;
    assert_eq!(unrelated.0, StatusCode::NOT_FOUND);

    let share = format!("/profiles/alex/family/{id}/descendants");
    let (status, reply) = send(
        &a,
        "alex",
        "POST",
        &share,
        Some(json!({
            "profile": "sam", "relationship": "PGRFTH"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    let (_, shared) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let row = &shared["items"][0];
    assert_eq!(row["relationship"], "PGRFTH");
    assert_eq!(row["notes"], "First recorded source.");
    assert_eq!(row["documents"][0]["id"], json!(doc));
    assert_eq!(row["can_edit_shared"], false);
    let other_id = row["id"].as_str().expect("recipient link id");
    assert_ne!(id, other_id);
    assert_eq!(send(&a, "sam", "GET", &foreign_file, None).await?, unrelated);
    let local_file = format!("/profiles/sam/family/{other_id}/documents/{doc}");
    let mut c = a.db.pool.acquire().await?;
    assert_eq!(a.rt.blobs.sweep_unkeyed(&mut c).await?, 0);
    drop(c);
    assert_eq!(send(&a, "sam", "GET", &local_file, None).await?.0, StatusCode::OK);

    let update = format!("/profiles/sam/family/{other_id}");
    let change = json!({
        "relationship": "PGRFTH", "shared_revision": row["shared_revision"],
        "display_name": "Ansel Valegrove", "deceased": true,
        "notes": "Original registry and a second receipt.",
        "conditions": [{"kind": "mi", "contributed_to_death": true, "source_note": "Registry TR-9"}]
    });
    assert_eq!(
        send(&a, "sam", "PUT", &update, Some(change.clone())).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &a,
            "alex",
            "POST",
            &share,
            Some(json!({
                "profile": "sam", "relationship": "PGRFTH", "editor": true
            }))
        )
        .await?
        .0,
        StatusCode::NO_CONTENT
    );
    let (status, edited) = send(&a, "sam", "PUT", &update, Some(change)).await?;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let (_, from_alex) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    let updated = &from_alex["items"][0];
    assert_eq!(updated["notes"], edited["notes"]);
    assert_eq!(updated["shared_revision"], edited["shared_revision"]);
    assert_eq!(updated["relationship"], "GGRFTH");
    assert_eq!(updated["born_date"], "1879-03");
    assert_eq!(updated["documents"][0]["id"], json!(doc));
    let one: i64 = sqlx::query_scalar("select count(*) from family_ancestor")
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(one, 1);
    let duplicated: i64 =
        sqlx::query_scalar("select count(*) from family_member where ancestor_id is not null and notes is not null")
            .fetch_one(&a.db.pool)
            .await?;
    assert_eq!(duplicated, 0);

    use std::io::{Cursor, Read};
    let mut archive = Cursor::new(Vec::new());
    let mut tx = a.db.pool.begin().await?;
    let manifest =
        ownhealth_ops::export::export_profile(&mut tx, &a.rt.blobs, a.family.profile("sam"), &mut archive, "zip")
            .await?;
    assert_eq!(manifest["counts"]["ownhealth/family_ancestor_document"], 1);
    let mut zip = zip::ZipArchive::new(archive)?;
    let mut records = String::new();
    zip.by_name("fhir/FamilyMemberHistory.ndjson")?
        .read_to_string(&mut records)?;
    let record: Value = serde_json::from_str(records.trim())?;
    assert_eq!(record["relationship"]["coding"][0]["code"], "PGRFTH");
    assert_eq!(record["condition"][0]["contributedToDeath"], true);
    assert!(family::ancestors::tagged(&record));
    let mut files = String::new();
    zip.by_name("fhir/DocumentReference.ndjson")?
        .read_to_string(&mut files)?;
    let document: Value = serde_json::from_str(files.trim())?;
    assert_eq!(document["id"], json!(doc));
    let pathname = document["content"][0]["attachment"]["url"]
        .as_str()
        .expect("archive evidence path");
    let mut contents = Vec::new();
    zip.by_name(pathname)?.read_to_end(&mut contents)?;
    assert_eq!(contents, bytes);
    tx.commit().await?;
    assert_eq!(send(&a, "sam", "DELETE", &update, None).await?.0, StatusCode::OK);
    assert_eq!(send(&a, "sam", "GET", &local_file, None).await?, unrelated);
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor_editor where user_id = $1",
            a.family.user("sam")
        )
        .await?,
        0,
    );
    let my_file = format!("/profiles/alex/family/{id}/documents/{doc}");
    assert_eq!(send(&a, "alex", "GET", &my_file, None).await?.0, StatusCode::OK);
    let mut tx = a.db.pool.begin().await?;
    let mut removed = Cursor::new(Vec::new());
    let manifest =
        ownhealth_ops::export::export_profile(&mut tx, &a.rt.blobs, a.family.profile("sam"), &mut removed, "zip")
            .await?;
    assert!(manifest["counts"].get("FamilyMemberHistory").is_none());
    assert_eq!(manifest["counts"]["ownhealth/family_ancestor_document"], 0);
    tx.commit().await?;

    Ok(())
}

/// Evidence deliberately has both a sealed item copy and a legacy plain copy.
async fn shared_with_evidence(a: &App) -> anyhow::Result<(Value, Uuid, String)> {
    use ownhealth_core::blobs::BlobOwner;
    let id = Uuid::new_v4();
    let bytes = b"Fictional family register page";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Pending(id), bytes)?;
    assert_eq!(a.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?, sha);
    sqlx::query(
        "insert into family_ancestor_document (id, staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), 'application/octet-stream', $5)",
    )
    .bind(id)
    .bind(a.family.profile("alex"))
    .bind(a.family.user("alex"))
    .bind(&sha)
    .bind(bytes.len() as i64)
    .execute(&a.db.pool)
    .await?;
    let (status, row) = send(
        a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship":"GGRFTH", "shared":true, "deceased":true, "attach_document_ids":[id]})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{row}");
    Ok((row, id, sha))
}

async fn assert_evidence_retired(a: &App, id: Uuid, sha: &str) -> R {
    use ownhealth_core::blobs::BlobOwner;
    ownhealth_auth::register();
    let live = count(
        a,
        "select count(*) from pending_key where item_id = $1 and wrapped_dek is not null",
        id,
    )
    .await?;
    assert_eq!(live, 0, "revoked evidence left a readable key");
    let live = count(
        a,
        "select count(*) from family_ancestor_document where id = $1 and revoked_at is null",
        id,
    )
    .await?;
    assert_eq!(live, 0, "evidence still holds a blob");
    let pending_dir = a.rt.settings.blobs_path().join("pending").join(id.simple().to_string());
    let context = a.rt.job_context();
    ownhealth_core::jobs::drain(
        &context,
        "core",
        5,
        Some(&[ownhealth_auth::household::UNLINK_JOB.to_string()]),
    )
    .await?;
    assert!(!pending_dir.exists(), "the sealed file stayed on disk");
    assert!(
        !a.rt.blobs.exists(BlobOwner::Reference, sha),
        "the plain file stayed on disk"
    );
    Ok(())
}

async fn imported_ancestor_with_evidence(a: &App) -> anyhow::Result<(Uuid, Uuid, Uuid, Uuid, String)> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::fhir::import_fhir;

    let alex = a.family.profile("alex");
    let mut tx = a.db.pool.begin().await?;
    let profile = ownhealth_core::access::get_profile(&mut tx, alex).await?.expect("Alex");
    let bundle = serde_json::to_vec(&json!({
        "resourceType": "Bundle", "type": "collection", "id": "synthetic-family-register",
        "identifier": {"system": "https://example.test/fhir", "value": "register"},
        "entry": [
            {"resource": {
                "resourceType": "Patient", "id": "alex",
                "name": [{"text": profile.display_name}], "birthDate": profile.birth_date
            }},
            {"resource": {
                "resourceType": "FamilyMemberHistory", "id": "synthetic-great-grandfather", "status": "completed",
                "patient": {"reference": "Patient/alex"}, "deceasedDate": "1948",
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
                "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "shared"}]}
            }}
        ]
    }))?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), &bundle)?;
    let doc = create_document(
        &mut tx,
        &NewDocument::upload(
            a.family.household_id,
            Some(alex),
            &sha,
            "application/fhir+json",
            bundle.len() as i64,
        ),
    )
    .await?
    .id;
    let summary = import_fhir(&mut tx, &a.rt.blobs, doc).await?;
    assert_eq!(summary.accepted, 1, "{summary:?}");
    let row = family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("imported ancestor");
    let ancestor = row.ancestor_id.expect("shared ancestor");
    let evidence = Uuid::new_v4();
    let bytes = b"Fictional registry page from the imported bundle's relative";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Pending(evidence), bytes)?;
    assert_eq!(a.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?, sha);
    sqlx::query(
        "insert into family_ancestor_document (id, ancestor_id, blob_sha256, mime, size_bytes)
         values ($1, $2, decode($3, 'hex'), 'application/octet-stream', $4)",
    )
    .bind(evidence)
    .bind(ancestor)
    .bind(&sha)
    .bind(bytes.len() as i64)
    .execute(&mut *tx)
    .await?;
    sqlx::query("insert into family_ancestor_editor (ancestor_id, user_id) values ($1, $2)")
        .bind(ancestor)
        .bind(a.family.user("alex"))
        .execute(&mut *tx)
        .await?;
    let edge = family::add_edge(
        &mut tx,
        &family::EdgeIn {
            profile_id: alex,
            from_member_id: row.id,
            to_member_id: None,
            relationship: family::EDGE_PARENT_OF.to_owned(),
        },
        &manual(alex),
        "person",
        None,
    )
    .await?
    .id;
    tx.commit().await?;
    Ok((doc, ancestor, edge, evidence, sha))
}

async fn assert_imported_ancestor_retired(a: &App, ancestor: Uuid, edge: Uuid, evidence: Uuid, sha: &str) -> R {
    let (member, edge_status, editors, revoked): (String, String, i64, bool) = sqlx::query_as(
        "select m.status, e.status, (select count(*) from family_ancestor_editor where ancestor_id = $1),
                (select revoked_at is not null from family_ancestor_document where id = $3)
         from family_member m join family_edge e on e.from_member_id = m.id
         where m.ancestor_id = $1 and e.id = $2",
    )
    .bind(ancestor)
    .bind(edge)
    .bind(evidence)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(
        (member.as_str(), edge_status.as_str(), editors, revoked),
        ("retracted", "retracted", 0, true)
    );
    assert_evidence_retired(a, evidence, sha).await
}

#[tokio::test]
async fn retracting_a_fhir_bundle_retires_its_shared_ancestor() -> R {
    let a = app().await?;
    let (doc, ancestor, edge, evidence, sha) = imported_ancestor_with_evidence(&a).await?;
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/retract"),
        Some(json!({"reason": "wrong profile"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_imported_ancestor_retired(&a, ancestor, edge, evidence, &sha).await
}

async fn let_alex_import_for_sam(a: &App) -> R {
    set_grant(
        &mut *a.db.pool.acquire().await?,
        a.family.user("alex"),
        a.family.profile("sam"),
        "caregiver",
        None,
        Some(a.family.user("sam")),
        None,
    )
    .await?;
    Ok(())
}

async fn move_imported_ancestor(target: &str, already_shared: bool) -> R {
    use ownhealth_core::blobs::BlobOwner;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let_alex_import_for_sam(&a).await?;
    let alex = a.family.profile("alex");
    let lucia = a.family.profile("lucia");
    let (doc, ancestor, edge, evidence, sha) = imported_ancestor_with_evidence(&a).await?;
    let mut conn = a.db.pool.acquire().await?;
    let old = family::list(&mut conn, alex, true).await?.pop().expect("Alex's link");
    if already_shared {
        family::ancestors::link_descendant(
            &mut conn,
            &old,
            lucia,
            "GGRFTH",
            false,
            a.family.user("alex"),
            &manual(lucia),
        )
        .await?;
    }
    let existing = family::list(&mut conn, lucia, true).await?.pop();
    // Alex is an editor of Sam's ancestor. Moving away from Alex's only link must end that grant.
    sqlx::query("update family_ancestor set created_by = $2 where id = $1")
        .bind(ancestor)
        .bind(a.family.user("sam"))
        .execute(&mut *conn)
        .await?;
    drop(conn);
    let (status, fixed) = send(
        &a, "alex", "PUT", &format!("/profiles/alex/family/{}", old.id),
        Some(json!({"relationship": old.relationship, "deceased": true, "shared_revision": old.ancestor_revision, "display_name": "Corrected Rivera",
                    "notes": "Corrected against a fictional family register"})),
    ).await?;
    assert_eq!(status, StatusCode::OK, "{fixed}");
    let revision: Uuid = serde_json::from_value(fixed["shared_revision"].clone())?;
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": target})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let kinds = ["import.fhir_bundle".into()];
    assert_eq!(
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?,
        1
    );
    let target_id = a.family.profile(target);
    let mut conn = a.db.pool.acquire().await?;
    let before_approval = family::list(&mut conn, target_id, true).await?;
    assert_eq!(before_approval.len(), usize::from(already_shared && target == "lucia"));
    let review: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'fhir_unmapped' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{review}/accept"), Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert!(family::list(&mut conn, alex, true).await?.is_empty());
    let rows = family::list(&mut conn, target_id, true).await?;
    assert_eq!(rows.len(), 1, "destination must have exactly one link");
    let moved = &rows[0];
    assert_eq!(
        moved.ancestor_id,
        Some(ancestor),
        "the ancestor must retain its identity"
    );
    assert_eq!(moved.ancestor_revision, Some(revision));
    assert_eq!(moved.display_name.as_deref(), Some("Corrected Rivera"));
    assert_eq!(
        moved.notes.as_deref(),
        Some("Corrected against a fictional family register")
    );
    if already_shared {
        let existing = existing.expect("Lucía's existing link");
        let lucia_rows = family::list(&mut conn, lucia, true).await?;
        assert_eq!(lucia_rows.len(), 1);
        assert_eq!(lucia_rows[0].id, existing.id);
        assert_eq!(lucia_rows[0].ancestor_revision, Some(revision));
    }
    let state: (i64, i64, bool, String) = sqlx::query_as(
        "select (select count(*) from family_ancestor),
                (select count(*) from family_ancestor_editor where ancestor_id = $1 and user_id = $4),
                (select revoked_at is not null from family_ancestor_document where id = $2 and ancestor_id = $1),
                (select status from family_edge where id = $3)",
    )
    .bind(ancestor)
    .bind(evidence)
    .bind(edge)
    .bind(a.family.user("alex"))
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(state, (1, 0, false, "retracted".into()));
    assert!(!family::ancestors::can_edit(&mut conn, ancestor, a.family.user("alex")).await?);
    ownhealth_core::jobs::drain(
        &a.rt.job_context(),
        "core",
        5,
        Some(&[ownhealth_auth::household::UNLINK_JOB.to_string()]),
    )
    .await?;
    assert!(a.rt.blobs.exists(BlobOwner::Pending(evidence), &sha));
    assert!(a.rt.blobs.exists(BlobOwner::Reference, &sha));
    Ok(())
}

#[tokio::test]
async fn moving_a_fhir_bundle_keeps_the_ancestor_shared_with_another_profile() -> R {
    move_imported_ancestor("sam", true).await
}

#[tokio::test]
async fn moving_a_fhir_bundle_to_an_existing_descendant_reuses_its_link() -> R {
    move_imported_ancestor("lucia", true).await
}

async fn fhir_bundle_shared_with_lucia(a: &App) -> anyhow::Result<(Uuid, family::Member)> {
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(a).await?;
    let alex = a.family.profile("alex");
    let target = a.family.profile("lucia");
    let mut tx = a.db.pool.begin().await?;
    let row = family::list(&mut tx, alex, true).await?.pop().expect("Alex's relative");
    family::ancestors::link_descendant(
        &mut tx,
        &row,
        target,
        "GGRFTH",
        false,
        a.family.user("alex"),
        &manual(target),
    )
    .await?;
    let existing = family::list(&mut tx, target, true).await?.pop().expect("Lucia's link");
    let sam = a.family.user("sam");
    let alex_user = a.family.user("alex");
    set_grant(&mut tx, sam, alex, "caregiver", None, Some(alex_user), None).await?;
    assert!(!family::ancestors::can_edit(&mut tx, ancestor, sam).await?);
    tx.commit().await?;
    Ok((doc, existing))
}

#[tokio::test]
async fn a_non_editor_can_move_and_reimport_a_fhir_bundle_without_duplicating_an_existing_link() -> R {
    let a = app().await?;
    let (doc, existing) = fhir_bundle_shared_with_lucia(&a).await?;
    let target = a.family.profile("lucia");
    match_fhir_patient(&a, target).await?;
    // Another file from the same issuer, with the same relative, that Lucía uploads after the move.
    let mut tx = a.db.pool.begin().await?;
    let fresh = copy_family_bundle(&a, &mut tx, doc, target, |_| {}).await?;
    tx.commit().await?;
    assign_family_bundle(&a, "sam", doc, "lucia").await?;
    let moved = family::list(&mut *a.db.pool.acquire().await?, target, true).await?;
    assert_eq!(moved.len(), 1);
    assert_eq!((moved[0].id, moved[0].ancestor_id), (existing.id, existing.ancestor_id));
    sqlx::query("update document set flags = flags - 'import' where id = $1")
        .bind(doc)
        .execute(&a.db.pool)
        .await?;
    let mut tx = a.db.pool.begin().await?;
    let summary = ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &a.rt.blobs, doc).await?;
    let rows = family::list(&mut tx, target, true).await?;
    assert_eq!(rows.len(), 1, "{summary:?}");
    assert_eq!((rows[0].id, rows[0].ancestor_id), (existing.id, existing.ancestor_id));
    assert_eq!(summary.reasons.get("duplicate"), Some(&1));

    // The settled move keeps Lucía's link manual, yet the issuer's later file still finds it.
    let summary = ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &a.rt.blobs, fresh).await?;
    let rows = family::list(&mut tx, target, true).await?;
    assert_eq!(rows.len(), 1, "{summary:?}");
    assert_eq!((rows[0].id, rows[0].ancestor_id), (existing.id, existing.ancestor_id));
    assert_eq!(
        (summary.accepted, summary.queued, summary.reasons.get("duplicate")),
        (0, 0, Some(&1)),
        "{summary:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_non_editor_cannot_correct_shared_facts_when_reusing_an_existing_link() -> R {
    let a = app().await?;
    let (doc, existing) = fhir_bundle_shared_with_lucia(&a).await?;
    assign_family_bundle(&a, "sam", doc, "lucia").await?;
    let item = moved_family_review(&a, doc).await?;
    let (status, body) = send(
        &a,
        "sam",
        "POST",
        &format!("/review/{item}/accept"),
        Some(json!({"edits": {"notes": "Reviewed against a fictional register"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "ancestor_editor_required");
    assert_eq!(
        body["detail"]["message"],
        "Only an editor of this relative can change its shared facts. You can accept it without changes."
    );
    assert_eq!(moved_family_review(&a, doc).await?, item);

    accept_moved_family_item(&a, "sam", doc, json!({})).await?;
    let rows = family::list(&mut *a.db.pool.acquire().await?, a.family.profile("lucia"), true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].id, rows[0].ancestor_revision),
        (existing.id, existing.ancestor_revision)
    );
    Ok(())
}

async fn copy_family_bundle(
    a: &App,
    tx: &mut sqlx::PgConnection,
    document: Uuid,
    profile: Uuid,
    update: impl FnOnce(&mut Value),
) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let alex = a.family.profile("alex");
    let hash: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(document)
        .fetch_one(&mut *tx)
        .await?;
    let mut bundle: Value = serde_json::from_slice(&a.rt.blobs.get_bytes(BlobOwner::Profile(alex), &hash)?)?;
    bundle["id"] = json!("second-synthetic-register-bundle");
    update(&mut bundle);
    let bytes = serde_json::to_vec(&bundle)?;
    let hash = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    Ok(create_document(
        tx,
        &NewDocument::upload(
            a.family.household_id,
            Some(profile),
            &hash,
            "application/fhir+json",
            bytes.len() as i64,
        ),
    )
    .await?
    .id)
}

#[tokio::test]
async fn a_duplicate_fhir_move_to_a_different_ancestor_keeps_the_source_evidence() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_ingest_structured::fhir::import_fhir;

    let a = app().await?;
    let (doc, ancestor, _, evidence, sha) = imported_ancestor_with_evidence(&a).await?;
    let target = a.family.profile("lucia");
    match_fhir_patient(&a, target).await?;
    let mut tx = a.db.pool.begin().await?;
    let other = copy_family_bundle(&a, &mut tx, doc, target, |_| {}).await?;
    assert_eq!(import_fhir(&mut tx, &a.rt.blobs, other).await?.accepted, 1);
    let existing = family::list(&mut tx, target, true).await?.pop().expect("first import");
    assert_ne!(existing.ancestor_id, Some(ancestor));
    tx.commit().await?;

    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    let item = moved_family_review(&a, doc).await?;
    let checks: Value = sqlx::query_scalar("select payload->'checks' from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.db.pool)
        .await?;
    assert!(
        checks.as_array().is_some_and(|checks| checks.iter().any(|check| {
            check["name"] == "ancestor_move"
                && check["reason"] == "conflict"
                && check["detail"] == "matches a different relative"
        })),
        "{checks}"
    );
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{item}/accept"),
        Some(json!({"edits": {}})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(moved_family_review(&a, doc).await?, item);

    let mut conn = a.db.pool.acquire().await?;
    let rows = family::list(&mut conn, target, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].id, rows[0].ancestor_id), (existing.id, existing.ancestor_id));
    let held: bool = sqlx::query_scalar(
        "select pending from family_ancestor_document_move where document_id = $1 and ancestor_id = $2",
    )
    .bind(doc)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?;
    assert!(held);
    assert_eq!(
        family::ancestors::documents(&mut conn, ancestor, true, None).await?[0].id,
        evidence
    );
    assert!(a.rt.blobs.exists(BlobOwner::Pending(evidence), &sha));
    Ok(())
}

#[tokio::test]
async fn a_duplicate_fhir_move_to_the_same_ancestor_settles_the_move() -> R {
    use ownhealth_ingest_structured::fhir::import_fhir;

    let a = app().await?;
    let (doc, ancestor, _, evidence, _) = imported_ancestor_with_evidence(&a).await?;
    let alex = a.family.profile("alex");
    let target = a.family.profile("lucia");
    match_fhir_patient(&a, target).await?;
    let mut tx = a.db.pool.begin().await?;
    let other = copy_family_bundle(&a, &mut tx, doc, target, |_| {}).await?;
    assert_eq!(import_fhir(&mut tx, &a.rt.blobs, other).await?.accepted, 1);
    let uploaded = family::list(&mut tx, target, true)
        .await?
        .pop()
        .expect("independent import");
    family::retract(&mut tx, uploaded.id, "fixture: match the original ancestor").await?;
    let original = family::list(&mut tx, alex, true)
        .await?
        .pop()
        .expect("original ancestor");
    family::ancestors::link_descendant(
        &mut tx,
        &original,
        target,
        "GGRFTH",
        false,
        a.family.user("alex"),
        &SrcRef::Id(uploaded.src_id),
    )
    .await?;
    let link = family::list(&mut tx, target, true)
        .await?
        .pop()
        .expect("same ancestor link")
        .id;
    tx.commit().await?;

    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    let mut conn = a.db.pool.acquire().await?;
    let pending: bool = sqlx::query_scalar(
        "select pending from family_ancestor_document_move where document_id = $1 and ancestor_id = $2",
    )
    .bind(doc)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?;
    assert!(!pending);
    let rows = family::list(&mut conn, target, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, link);
    assert_eq!(
        family::ancestors::documents(&mut conn, ancestor, true, None).await?[0].id,
        evidence
    );
    Ok(())
}

#[tokio::test]
async fn moving_the_bundle_that_supplied_a_shared_correction_keeps_the_ancestor() -> R {
    use ownhealth_ingest_structured::fhir::import_fhir;

    let a = app().await?;
    let (doc, ancestor, _, evidence, _) = imported_ancestor_with_evidence(&a).await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let_alex_import_for_sam(&a).await?;
    let mut tx = a.db.pool.begin().await?;
    let correction = copy_family_bundle(&a, &mut tx, doc, alex, |bundle| {
        bundle["entry"][1]["resource"]["note"] = json!([{"text":"Fictional register amendment"}]);
    })
    .await?;
    assert_eq!(import_fhir(&mut tx, &a.rt.blobs, correction).await?.queued, 1);
    tx.commit().await?;
    accept_moved_family_item(&a, "alex", correction, json!({})).await?;
    let mut conn = a.db.pool.acquire().await?;
    let before = family::list(&mut conn, alex, true)
        .await?
        .pop()
        .expect("corrected ancestor");
    assert_eq!(before.notes.as_deref(), Some("Fictional register amendment"));

    assign_family_bundle(&a, "alex", correction, "sam").await?;
    accept_moved_family_item(&a, "alex", correction, json!({})).await?;
    let rows = family::list(&mut conn, sam, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ancestor_id, Some(ancestor));
    assert_eq!(rows[0].ancestor_revision, before.ancestor_revision);
    assert_eq!(rows[0].notes.as_deref(), Some("Fictional register amendment"));
    assert!(
        family::get(&mut conn, before.id)
            .await?
            .is_some_and(|row| row.status == "current")
    );
    assert_eq!(
        family::ancestors::documents(&mut conn, ancestor, true, None).await?[0].id,
        evidence
    );
    Ok(())
}

async fn match_fhir_patient(a: &App, target: Uuid) -> R {
    sqlx::query(
        "update profile target set display_name = source.display_name, birth_date = source.birth_date
         from profile source where target.id = $1 and source.id = $2",
    )
    .bind(target)
    .bind(a.family.profile("alex"))
    .execute(&a.db.pool)
    .await?;
    Ok(())
}

async fn assign_family_bundle(a: &App, actor: &str, doc: Uuid, target: &str) -> R {
    ownhealth_ingest_structured::register();
    let (status, body) = send(
        a,
        actor,
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": target})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    drain_assigned_family_bundle(a).await
}

async fn drain_assigned_family_bundle(a: &App) -> R {
    assert_eq!(
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&["import.fhir_bundle".into()])).await?,
        1,
    );
    Ok(())
}

async fn moved_family_review(a: &App, doc: Uuid) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'fhir_unmapped' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?)
}

async fn accept_moved_family_item(a: &App, actor: &str, doc: Uuid, edits: Value) -> R {
    let item = moved_family_review(a, doc).await?;
    let (status, body) = send(
        a,
        actor,
        "POST",
        &format!("/review/{item}/accept"),
        Some(json!({"edits": edits})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

async fn fhir_move_without_sharing_authority(auto: bool, editor: bool, read_records: bool, sensitive: bool) -> R {
    let a = app().await?;
    let (doc, ancestor, _, evidence, _) = imported_ancestor_with_evidence(&a).await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let target = a.family.profile("lucia");
    let alex_user = a.family.user("alex");
    let sam_user = a.family.user("sam");
    let mut tx = a.db.pool.begin().await?;
    let row = family::list(&mut tx, alex, true).await?.pop().expect("Alex's relative");
    family::ancestors::link_descendant(&mut tx, &row, sam, "GGRFTH", false, alex_user, &manual(sam)).await?;
    if editor {
        family::ancestors::set_editor(&mut tx, ancestor, alex_user, sam, true).await?;
    }
    let mut corrected = MemberIn::new(alex, &row.relationship);
    corrected.deceased = true;
    corrected.display_name = Some("Private correction".into());
    if sensitive {
        corrected.sensitivity = vec!["mental_health".into()];
    }
    family::ancestors::correct(&mut tx, &row, &corrected, alex_user).await?;
    let mut scopes = scope_set(["read:summary", "read:labs"]);
    if read_records {
        scopes.insert("read:records".into());
    }
    set_grant(&mut tx, sam_user, alex, "caregiver", None, Some(alex_user), None).await?;
    set_grant(
        &mut tx,
        sam_user,
        target,
        "caregiver",
        Some(&scopes),
        Some(alex_user),
        None,
    )
    .await?;
    tx.commit().await?;
    if auto {
        match_fhir_patient(&a, target).await?;
    }
    assign_family_bundle(&a, "sam", doc, "lucia").await?;
    if !auto {
        if read_records {
            accept_moved_family_item(&a, "sam", doc, json!({})).await?;
        } else {
            // The HTTP endpoint already hides FHIR review items without read:records.
            // Exercise the accept handler's own checks, as it also serves in-process callers.
            let item = moved_family_review(&a, doc).await?;
            let mut tx = a.db.pool.begin().await?;
            ownhealth_core::review::accept(&mut tx, item, sam_user, None).await?;
            tx.commit().await?;
        }
    }
    let mut conn = a.db.pool.acquire().await?;
    let rows = family::list(&mut conn, target, true).await?;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].ancestor_id.is_some());
    assert_ne!(
        rows[0].ancestor_id,
        Some(ancestor),
        "the moved document shared private history and evidence"
    );
    assert_eq!(rows[0].display_name, None);
    assert!(rows[0].sensitivity.is_empty());
    let original = family::list(&mut conn, sam, true).await?;
    assert_eq!(original[0].display_name.as_deref(), Some("Private correction"));
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor_document where id = $1 and revoked_at is null",
            evidence
        )
        .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn fhir_move_auto_accept_cannot_share_an_ancestor_without_editor_access() -> R {
    fhir_move_without_sharing_authority(true, false, true, false).await
}

#[tokio::test]
async fn fhir_move_review_cannot_share_a_sensitive_ancestor_without_sensitive_read() -> R {
    fhir_move_without_sharing_authority(false, true, true, true).await
}

#[tokio::test]
async fn fhir_move_review_cannot_share_an_ancestor_without_records_read() -> R {
    fhir_move_without_sharing_authority(false, true, false, false).await
}

#[tokio::test]
async fn a_reviewed_fhir_move_keeps_the_reviewers_clinical_edits() -> R {
    let a = app().await?;
    let_alex_import_for_sam(&a).await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;
    accept_moved_family_item(
        &a,
        "alex",
        doc,
        json!({
            "display_name": "Corrected synthetic relative",
            "born_year": 1901,
            "death_date": null,
            "death_age": 47,
            "notes": "Verified in the fictional family register",
            "conditions": [mi_at(39)],
        }),
    )
    .await?;
    let rows = family::list(&mut *a.db.pool.acquire().await?, a.family.profile("sam"), true).await?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.ancestor_id, Some(ancestor));
    assert_eq!(row.display_name.as_deref(), Some("Corrected synthetic relative"));
    assert_eq!(row.born_year, Some(1901));
    assert_eq!(row.death_date, None);
    assert_eq!(row.death_precision, None);
    assert_eq!(row.death_age, Some(47));
    assert_eq!(row.notes.as_deref(), Some("Verified in the fictional family register"));
    assert_eq!(row.conditions.0[0].onset_age, Some(39));
    Ok(())
}

#[tokio::test]
async fn moving_a_fhir_bundle_with_one_descendant_keeps_the_ancestor_and_evidence() -> R {
    move_imported_ancestor("sam", false).await
}

#[tokio::test]
async fn a_matching_fhir_move_relinks_on_auto_accept() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let_alex_import_for_sam(&a).await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let sam = a.family.profile("sam");
    // The duplicate patient identity lets the synthetic bundle match on its new profile.
    sqlx::query(
        "update profile target set display_name = source.display_name, birth_date = source.birth_date
         from profile source where target.id = $1 and source.id = $2",
    )
    .bind(sam)
    .bind(a.family.profile("alex"))
    .execute(&a.db.pool)
    .await?;
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": "sam"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&["import.fhir_bundle".into()])).await?,
        1,
    );
    let rows = family::list(&mut *a.db.pool.acquire().await?, sam, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ancestor_id, Some(ancestor));
    Ok(())
}

async fn correct_imported_ancestor(a: &App) -> anyhow::Result<Uuid> {
    let alex = a.family.profile("alex");
    let mut conn = a.db.pool.acquire().await?;
    let original = family::list(&mut conn, alex, true)
        .await?
        .pop()
        .expect("imported relative");
    let mut corrected = MemberIn::new(alex, &original.relationship);
    corrected.deceased = true;
    corrected.display_name = Some("Corrected synthetic relative".into());
    corrected.conditions = vec![mi_at(39)];
    Ok(family::ancestors::correct(&mut conn, &original, &corrected, a.family.user("alex")).await?)
}

async fn assert_independent_fhir_ancestor(a: &App, target: &str, doc: Uuid, original: Uuid) -> R {
    let profile = a.family.profile(target);
    let rows = family::list(&mut *a.db.pool.acquire().await?, profile, true).await?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    let ancestor = row.ancestor_id.expect("independent ancestor");
    assert_ne!(ancestor, original);
    assert_eq!(row.relationship, "GGRFTH");

    let received: Value =
        sqlx::query_scalar("select facts from family_ancestor_revision where ancestor_id = $1 and previous_id is null")
            .bind(original)
            .fetch_one(&a.db.pool)
            .await?;
    let (facts, previous, source_doc, source_profile): (Value, Option<Uuid>, Uuid, Uuid) = sqlx::query_as(
        "select r.facts, r.previous_id, s.document_id, s.profile_id
         from family_ancestor_revision r
         join family_member m on m.ancestor_id = r.ancestor_id
         join src s on s.id = m.src_id
         where r.id = $1 and m.id = $2",
    )
    .bind(row.ancestor_revision)
    .bind(row.id)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(facts, received);
    assert_eq!(previous, None);
    assert_eq!((source_doc, source_profile), (doc, profile));
    assert_eq!(
        count(
            a,
            "select count(*) from family_ancestor_document where ancestor_id = $1",
            ancestor
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn rejecting_and_reopening_a_fhir_move_imports_an_independent_ancestor() -> R {
    let a = app().await?;
    let (doc, original) = fhir_bundle_shared_with_lucia(&a).await?;
    let ancestor = original.ancestor_id.expect("shared ancestor");
    let revision = correct_imported_ancestor(&a).await?;
    let_alex_import_for_sam(&a).await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;

    let item = moved_family_review(&a, doc).await?;
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{item}/reject"),
        Some(json!({"reason": "verify the fictional register"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "rejected");

    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/reopen"), None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "open");
    assert_eq!(moved_family_review(&a, doc).await?, item);
    // Alex's own link left with the file and the rejected move no longer waits. Alex still edits
    // the relative he created through Lucía's link, because he is her guardian.
    assert!(family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, a.family.user("alex")).await?);
    accept_moved_family_item(&a, "alex", doc, json!({})).await?;
    assert_independent_fhir_ancestor(&a, "sam", doc, ancestor).await?;

    let rows = family::list(&mut *a.db.pool.acquire().await?, a.family.profile("lucia"), true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].id, rows[0].ancestor_revision), (original.id, Some(revision)));
    let evidence = "select count(*) from family_ancestor_document where ancestor_id = $1 and revoked_at is null";
    assert_eq!(count(&a, evidence, ancestor).await?, 1);
    Ok(())
}

async fn reassign_pending_fhir_move(first_actor: &str, second_actor: &str, target: &str) -> R {
    let a = app().await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let revision = correct_imported_ancestor(&a).await?;
    let alex = a.family.user("alex");
    let sam = a.family.user("sam");
    let alex_profile = a.family.profile("alex");
    let_alex_import_for_sam(&a).await?;
    set_grant(
        &mut *a.db.pool.acquire().await?,
        sam,
        alex_profile,
        "caregiver",
        None,
        Some(alex),
        None,
    )
    .await?;

    assign_family_bundle(&a, first_actor, doc, "sam").await?;
    let held = moved_family_review(&a, doc).await?;
    let pending = "select count(*) from family_ancestor_document_move where document_id = $1 and pending";
    let editors = "select count(*) from family_ancestor_editor where ancestor_id = $1";
    assert_eq!(count(&a, pending, doc).await?, 1);
    assert_eq!(count(&a, editors, ancestor).await?, 1);

    let actor = a.family.user(second_actor);
    let can_edit = family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, actor).await?;
    assert_eq!(can_edit, second_actor == "alex");
    let target_profile = a.family.profile(target);
    if target_profile != alex_profile {
        match_fhir_patient(&a, target_profile).await?;
    }
    let (status, body) = send(
        &a,
        second_actor,
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": target})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending_move: (Uuid, Uuid, Uuid) = sqlx::query_as(
        "select d.profile_id, (d.flags->>'fhir_move_actor')::uuid, f.ancestor_id
         from document d join family_ancestor_document_move f on f.document_id = d.id
         where d.id = $1 and f.pending",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(pending_move, (target_profile, actor, ancestor));
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(held)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(status, "dismissed");
    drain_assigned_family_bundle(&a).await?;
    assert_eq!(count(&a, pending, doc).await?, 0);
    let sam_rows = family::list(&mut *a.db.pool.acquire().await?, a.family.profile("sam"), true).await?;
    assert!(sam_rows.is_empty());

    if can_edit {
        let rows = family::list(&mut *a.db.pool.acquire().await?, target_profile, true).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].ancestor_id, rows[0].ancestor_revision),
            (Some(ancestor), Some(revision))
        );
    } else {
        assert_independent_fhir_ancestor(&a, target, doc, ancestor).await?;
        assert_eq!(count(&a, editors, ancestor).await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_non_editor_reassigning_a_held_fhir_move_imports_an_independent_ancestor() -> R {
    reassign_pending_fhir_move("alex", "sam", "lucia").await
}

#[tokio::test]
async fn an_editor_reassigning_a_held_fhir_move_reuses_the_shared_ancestor() -> R {
    reassign_pending_fhir_move("sam", "alex", "lucia").await
}

#[tokio::test]
async fn a_held_fhir_move_back_to_the_original_profile_reuses_the_shared_ancestor() -> R {
    reassign_pending_fhir_move("sam", "alex", "alex").await
}

async fn close_pending_fhir_move(action: &str, closed_status: &str) -> R {
    let a = app().await?;
    let_alex_import_for_sam(&a).await?;
    let (doc, ancestor, _, evidence, sha) = imported_ancestor_with_evidence(&a).await?;
    // Alex holds an editor grant and loses his only descendant link when the document moves.
    sqlx::query("update family_ancestor set created_by = $2 where id = $1")
        .bind(ancestor)
        .bind(a.family.user("sam"))
        .execute(&a.db.pool)
        .await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;
    let item = moved_family_review(&a, doc).await?;
    let move_state = "select count(*) from family_ancestor_document_move where document_id = $1 and pending";
    let editor_state = "select count(*) from family_ancestor_editor where ancestor_id = $1";
    assert_eq!(count(&a, move_state, doc).await?, 1);
    assert_eq!(count(&a, editor_state, ancestor).await?, 1);
    let revoked: bool = sqlx::query_scalar("select revoked_at is not null from family_ancestor_document where id = $1")
        .bind(evidence)
        .fetch_one(&a.db.pool)
        .await?;
    assert!(!revoked, "evidence was revoked while the move was pending");
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{item}/{action}"),
        Some(json!({"reason": "the fictional register belongs elsewhere"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], closed_status);
    assert_eq!(count(&a, move_state, doc).await?, 0);
    assert_eq!(count(&a, editor_state, ancestor).await?, 0);
    assert_evidence_retired(&a, evidence, &sha).await
}

#[tokio::test]
async fn dismissing_the_last_pending_fhir_move_retires_the_ancestor_evidence() -> R {
    close_pending_fhir_move("dismiss", "dismissed").await
}

#[tokio::test]
async fn rejecting_the_last_pending_fhir_move_revokes_unlinked_editor_grants() -> R {
    close_pending_fhir_move("reject", "rejected").await
}

#[tokio::test]
async fn a_pending_fhir_move_does_not_keep_another_descendants_withdrawn_editor_grant() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.user("alex");
    let sam = a.family.user("sam");
    let sam_profile = a.family.profile("sam");
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let mut conn = a.db.pool.acquire().await?;
    let source = family::list(&mut conn, a.family.profile("alex"), true)
        .await?
        .pop()
        .expect("Alex's link");
    family::ancestors::link_descendant(
        &mut conn,
        &source,
        sam_profile,
        "GGRFTH",
        false,
        alex,
        &manual(sam_profile),
    )
    .await?;
    family::ancestors::set_editor(&mut conn, ancestor, alex, sam_profile, true).await?;
    let withdrawn = family::list(&mut conn, sam_profile, true)
        .await?
        .pop()
        .expect("Sam's link");
    assert!(family::ancestors::can_edit(&mut conn, ancestor, sam).await?);
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": "lucia"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &a,
        "sam",
        "DELETE",
        &format!("/profiles/sam/family/{}", withdrawn.id),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!family::ancestors::can_edit(&mut conn, ancestor, sam).await?);

    assert_eq!(
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&["import.fhir_bundle".into()])).await?,
        1,
    );
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'fhir_unmapped' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&mut *conn)
    .await?;
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let editors: Vec<Uuid> = sqlx::query_scalar("select user_id from family_ancestor_editor where ancestor_id = $1")
        .bind(ancestor)
        .fetch_all(&mut *conn)
        .await?;
    assert!(editors.is_empty(), "the settled move retained grants: {editors:?}");
    Ok(())
}

#[tokio::test]
async fn document_retraction_locks_ancestors_in_id_order() -> R {
    use std::time::Duration;

    let a = app().await?;
    let alex = a.family.profile("alex");
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::ensure_src;

    let mut setup = a.db.pool.begin().await?;
    let doc = create_document(
        &mut setup,
        &NewDocument::upload(
            a.family.household_id,
            Some(alex),
            &"01".repeat(32),
            "application/fhir+json",
            1,
        ),
    )
    .await?
    .id;
    let src = ensure_src(
        &mut setup,
        &SrcRef::New(SrcIn {
            document_id: Some(doc),
            import_ref: Some("synthetic-family-register/FamilyMemberHistory/lock-order".into()),
            profile_id: Some(alex),
            ..SrcIn::new("fhir_import")
        }),
        Some(alex),
    )
    .await?;
    let [smaller, larger] = [Uuid::from_u128(1), Uuid::from_u128(2)];
    for (member, ancestor) in [(smaller, larger), (larger, smaller)] {
        sqlx::query("insert into family_ancestor (id, household_id) values ($1, $2)")
            .bind(ancestor)
            .bind(a.family.household_id)
            .execute(&mut *setup)
            .await?;
        sqlx::query(
            "insert into family_member (id, profile_id, ancestor_id, relationship, deceased, src_id, fhir)
             values ($1, $2, $3, 'GGRFTH', true, $4, '{}')",
        )
        .bind(member)
        .bind(alex)
        .bind(ancestor)
        .bind(&src)
        .execute(&mut *setup)
        .await?;
    }
    setup.commit().await?;
    let mut old = a.db.pool.begin().await?;
    let blocker: i32 =
        sqlx::query_scalar("select pg_backend_pid() from family_ancestor where id = $1 for no key update")
            .bind(smaller)
            .fetch_one(&mut *old)
            .await?;
    let pool = a.db.pool.clone();
    let retraction = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        ownhealth_ingest_structured::retract::retract_document_facts(&mut tx, doc, "synthetic withdrawal").await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    });
    wait_for_any_lock_wait(&a.db.pool, blocker).await?;
    let probe = sqlx::query("select id from family_ancestor where id = $1 for no key update nowait")
        .bind(larger)
        .execute(&a.db.pool)
        .await;
    old.rollback().await?;
    tokio::time::timeout(Duration::from_secs(5), retraction).await???;
    assert!(
        probe.is_ok(),
        "the larger ancestor was locked before the smaller one: {probe:?}"
    );
    Ok(())
}

#[tokio::test]
async fn retracting_the_last_descendant_retires_ancestor_evidence() -> R {
    let a = app().await?;
    let (row, doc, sha) = shared_with_evidence(&a).await?;
    let member = row["id"].as_str().expect("shared member ID");
    let path = format!("/profiles/alex/family/{member}");
    assert_eq!(send(&a, "alex", "DELETE", &path, None).await?.0, StatusCode::OK);
    assert_evidence_retired(&a, doc, &sha).await?;
    let historical = family::get(&mut *a.db.pool.acquire().await?, member.parse()?)
        .await?
        .expect("historical member");
    assert_eq!(historical.status, "retracted");
    Ok(())
}

#[tokio::test]
async fn deleting_the_last_descendant_profile_retires_ancestor_evidence() -> R {
    let a = app().await?;
    let (_, doc, sha) = shared_with_evidence(&a).await?;
    let mut tx = a.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("alex")).await?;
    tx.commit().await?;
    assert_evidence_retired(&a, doc, &sha).await
}

#[tokio::test]
async fn detaching_evidence_retires_its_copies_without_retracting_the_ancestor() -> R {
    let a = app().await?;
    let (row, doc, sha) = shared_with_evidence(&a).await?;
    let member = row["id"].as_str().expect("shared member ID");
    let path = format!("/profiles/alex/family/{member}");
    let (status, edited) = send(
        &a, "alex", "PUT", &path,
        Some(json!({"relationship":"GGRFTH", "deceased":true, "shared_revision":row["shared_revision"], "detach_document_ids":[doc]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["id"], row["id"]);
    assert_eq!(edited["documents"], json!([]));
    assert_evidence_retired(&a, doc, &sha).await
}

async fn share_with_sam_as_editor(a: &App, row: &Value) -> R {
    let member = row["id"].as_str().expect("shared member ID");
    let (status, response) = send(
        a,
        "alex",
        "POST",
        &format!("/profiles/alex/family/{member}/descendants"),
        Some(json!({"profile":"sam", "relationship":"GGRFTH", "editor":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    Ok(())
}

#[tokio::test]
async fn a_listed_editor_cannot_change_the_editor_list() -> R {
    let a = app().await?;
    let (row, _, _) = shared_with_evidence(&a).await?;
    share_with_sam_as_editor(&a, &row).await?;
    let (_, sam) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    assert_eq!(sam["items"][0]["can_edit_shared"], true);
    let sam_link = sam["items"][0]["id"].as_str().expect("Sam's link");
    let (status, _) = send(
        &a,
        "sam",
        "POST",
        &format!("/profiles/sam/family/{sam_link}/descendants"),
        Some(json!({"profile":"alex", "relationship":"GGRFTH", "editor":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a listed editor changed the editor list");
    Ok(())
}

#[tokio::test]
async fn deleting_a_descendant_profile_removes_its_editor_grant_and_keeps_shared_evidence() -> R {
    let a = app().await?;
    let (row, doc, _) = shared_with_evidence(&a).await?;
    share_with_sam_as_editor(&a, &row).await?;
    let mut tx = a.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("sam")).await?;
    tx.commit().await?;
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor_editor where user_id = $1",
            a.family.user("sam")
        )
        .await?,
        0,
    );
    let member = row["id"].as_str().expect("shared member ID");
    let file = format!("/profiles/alex/family/{member}/documents/{doc}");
    assert_eq!(send(&a, "alex", "GET", &file, None).await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn a_shared_download_requires_access_to_the_ancestors_current_sensitivity() -> R {
    let a = app().await?;
    let (row, doc, _) = shared_with_evidence(&a).await?;
    let (status, no_evidence) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship":"GGRMTH", "shared":true, "deceased":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{no_evidence}");
    set_grant(
        &mut *a.db.pool.acquire().await?,
        a.family.user("sam"),
        a.family.profile("alex"),
        "viewer",
        Some(&scope_set(["read:records"])),
        None,
        None,
    )
    .await?;
    let uri = |member: &Value| {
        format!(
            "/profiles/alex/family/{}/documents/{doc}",
            member["id"].as_str().expect("shared member ID")
        )
    };
    let no_link = send(&a, "sam", "GET", &uri(&no_evidence), None).await?;
    assert_eq!(no_link.0, StatusCode::NOT_FOUND);
    assert_eq!(send(&a, "sam", "GET", &uri(&row), None).await?.0, StatusCode::OK);

    let path = format!(
        "/profiles/alex/family/{}",
        row["id"].as_str().expect("shared member ID")
    );
    let (status, response) = send(&a, "alex", "PUT", &path, Some(json!({
        "relationship":"GGRFTH", "deceased":true, "shared_revision":row["shared_revision"], "sensitivity":["mental_health"]
    }))).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(send(&a, "sam", "GET", &uri(&row), None).await?, no_link);
    assert_eq!(send(&a, "alex", "GET", &uri(&row), None).await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn withdrawing_a_descendant_link_removes_its_editor_even_while_other_links_remain() -> R {
    let a = app().await?;
    let (row, _, _) = shared_with_evidence(&a).await?;
    share_with_sam_as_editor(&a, &row).await?;
    let (_, family) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let link = family["items"][0]["id"].as_str().expect("Sam's link");
    let uri = format!("/profiles/sam/family/{link}");
    assert_eq!(send(&a, "sam", "DELETE", &uri, None).await?.0, StatusCode::OK);
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor_editor where user_id = $1",
            a.family.user("sam")
        )
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn the_staged_evidence_picker_audits_its_returned_ids() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let user = a.family.user("alex");
    let sha = "a".repeat(64);
    let staged: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         values ($1, $2, decode($3, 'hex'), 'application/octet-stream', 1) returning id",
    )
    .bind(profile)
    .bind(user)
    .bind(sha)
    .fetch_one(&a.db.pool)
    .await?;
    let (status, response) = send(&a, "alex", "GET", "/profiles/alex/family/evidence", None).await?;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["items"][0]["id"], json!(staged));
    let audited: Vec<Vec<String>> = sqlx::query_scalar(
        "select resource_ids from audit_event where profile_id = $1 and actor_id = $2
         and action = 'read' and resource_type = 'family_ancestor_document' order by id",
    )
    .bind(profile)
    .bind(user)
    .fetch_all(&a.db.pool)
    .await?;
    assert_eq!(audited, vec![vec![staged.to_string()]]);
    Ok(())
}

fn evidence_body() -> &'static str {
    "--fictional-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"register.txt\"\r\n\r\n\
     Fictional register page\r\n--fictional-boundary--\r\n"
}

async fn evidence_request(a: &App, uri: &str, body: Body) -> anyhow::Result<Request<Body>> {
    let mut conn = a.rt.pool.acquire().await?;
    let secret = create_session(&mut conn, a.family.user("alex"), None, None, "passkey").await?;
    Ok(Request::post(uri)
        .header(header::COOKIE, format!("{COOKIE}={secret}"))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=fictional-boundary")
        .body(body)?)
}

#[tokio::test]
async fn both_evidence_uploads_reject_an_invalid_sensitivity_flag() -> R {
    let a = app().await?;
    let (member, initial, _) = shared_with_evidence(&a).await?;
    let member = member["id"].as_str().expect("shared member ID");
    let paths = [
        "/profiles/alex/family/evidence".to_string(),
        format!("/profiles/alex/family/{member}/documents"),
    ];
    let router = ownhealth_api::router().with_state(a.rt.clone());
    let mut statuses = Vec::new();
    for path in &paths {
        for query in [
            "sensitive=TRUE",
            "sensitive=unrecognized",
            "sensitive=true&sensitive=false",
        ] {
            let uri = format!("{path}?{query}");
            let request = evidence_request(&a, &uri, Body::from(evidence_body())).await?;
            statuses.push(router.clone().oneshot(request).await?.status());
        }
    }
    assert_eq!(statuses, vec![StatusCode::BAD_REQUEST; 6]);
    let saved: Vec<Uuid> = sqlx::query_scalar("select id from family_ancestor_document")
        .fetch_all(&a.db.pool)
        .await?;
    assert_eq!(saved, vec![initial]);

    for path in paths {
        for (query, expected) in [("", false), ("?sensitive=false", false), ("?sensitive=true", true)] {
            let uri = format!("{path}{query}");
            let request = evidence_request(&a, &uri, Body::from(evidence_body())).await?;
            let response = router.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
            let row: Value = serde_json::from_slice(&bytes)?;
            let id: Uuid = row["id"].as_str().expect("evidence ID").parse()?;
            let sensitive: bool = sqlx::query_scalar("select sensitivity from family_ancestor_document where id = $1")
                .bind(id)
                .fetch_one(&a.db.pool)
                .await?;
            assert_eq!(sensitive, expected);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_paused_evidence_upload_does_not_lock_the_profile_or_ancestor() -> R {
    use axum::body::Bytes;
    use std::{convert::Infallible, time::Duration};
    use tokio::sync::oneshot;

    let a = app().await?;
    let (row, _, _) = shared_with_evidence(&a).await?;
    let member: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let ancestor: Uuid = sqlx::query_scalar("select ancestor_id from family_member where id = $1")
        .bind(member)
        .fetch_one(&a.db.pool)
        .await?;
    let (polled, polling) = oneshot::channel();
    let (send_body, body_ready) = oneshot::channel();
    let body = Body::from_stream(futures::stream::once(async move {
        let _ = polled.send(());
        body_ready.await.expect("resume multipart body");
        Ok::<_, Infallible>(Bytes::from_static(evidence_body().as_bytes()))
    }));
    let uri = format!("/profiles/alex/family/{member}/documents");
    let req = evidence_request(&a, &uri, body).await?;
    let router = ownhealth_api::router().with_state(a.rt.clone());
    let response = tokio::spawn(router.oneshot(req));
    tokio::time::timeout(Duration::from_secs(5), polling).await??;

    let locking = sqlx::query(
        "select p.id, a.id from profile p cross join family_ancestor a
         where p.id = $1 and a.id = $2 for no key update of p, a nowait",
    )
    .bind(a.family.profile("alex"))
    .bind(ancestor)
    .execute(&a.db.pool)
    .await;
    let _ = send_body.send(());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), response).await???.status(),
        StatusCode::CREATED
    );
    assert!(
        locking.is_ok(),
        "upload is waiting for request bytes with mutation locks held: {locking:?}"
    );
    Ok(())
}

#[tokio::test]
async fn sharing_rechecks_the_source_sensitivity_after_locking_the_ancestor() -> R {
    use std::time::Duration;

    let a = app().await?;
    let (row, _, _) = shared_with_evidence(&a).await?;
    share_with_sam_as_editor(&a, &row).await?;
    let alex = a.family.profile("alex");
    let actor = a.family.user("sam");
    let member: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let uri = format!("/profiles/alex/family/{member}/descendants");
    let mut conn = a.rt.pool.acquire().await?;
    let recipient =
        ownhealth_core::access::create_user(&mut conn, a.family.household_id, "Neri Loom", "en", None).await?;
    let target = ownhealth_core::access::create_profile(
        &mut conn,
        &ownhealth_core::access::ProfileIn {
            household_id: a.family.household_id,
            slug: "neri".into(),
            display_name: "Neri Loom".into(),
            user_id: Some(recipient),
            ..ownhealth_core::access::ProfileIn::default()
        },
    )
    .await?;
    let payload = json!({"profile":target, "relationship":"GGRFTH"});
    set_grant(
        &mut conn,
        actor,
        alex,
        "caregiver",
        Some(&scope_set(["read:records"])),
        None,
        None,
    )
    .await?;
    let secret = create_session(&mut conn, actor, None, None, "passkey").await?;
    drop(conn);

    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    let source = family::get(&mut tx, member).await?.expect("source link");
    let mut corrected = MemberIn::new(alex, &source.relationship);
    corrected.deceased = true;
    corrected.sensitivity = vec!["mental_health".into()];
    family::ancestors::correct(&mut tx, &source, &corrected, a.family.user("alex")).await?;

    let rt = a.rt.clone();
    let actor_uri = uri.clone();
    let actor_payload = payload.clone();
    let share =
        tokio::spawn(async move { send_with_secret(rt, secret, "POST", &actor_uri, Some(actor_payload)).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid))
                 and query like '%from family_ancestor%for no key update%')",
            )
            .bind(blocker)
            .fetch_one(&a.db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await??;
    tx.commit().await?;

    let raced = tokio::time::timeout(Duration::from_secs(5), share).await???;
    let hidden = send(&a, "sam", "POST", &uri, Some(payload)).await?;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND);
    assert_eq!(raced, hidden, "share exposed a revision the caller cannot read");
    assert_eq!(
        count(
            &a,
            "select count(*) from family_member where ancestor_id = $1 and status = 'current'",
            source.ancestor_id.expect("ancestor")
        )
        .await?,
        2,
    );
    Ok(())
}

#[tokio::test]
async fn a_shared_download_audits_the_evidence_id() -> R {
    let a = app().await?;
    let (row, first, _) = shared_with_evidence(&a).await?;
    let link = row["id"].as_str().expect("shared member ID");
    let uri = format!("/profiles/alex/family/{link}/documents");
    let request = evidence_request(&a, &uri, Body::from(evidence_body())).await?;
    let response = ownhealth_api::router()
        .with_state(a.rt.clone())
        .oneshot(request)
        .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let second: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024).await?)?;

    for id in [
        first.to_string(),
        second["id"].as_str().expect("evidence ID").to_string(),
    ] {
        assert_eq!(
            send(&a, "alex", "GET", &format!("{uri}/{id}"), None).await?.0,
            StatusCode::OK
        );
    }
    let events: Vec<(String, Vec<String>)> = sqlx::query_as(
        "select resource_type, resource_ids from audit_event where profile_id = $1
         and action = 'read' and tool = 'family' order by id",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.db.pool)
    .await?;
    assert_eq!(
        events,
        vec![
            ("family_ancestor_document".into(), vec![first.to_string()]),
            (
                "family_ancestor_document".into(),
                vec![second["id"].as_str().expect("evidence ID").to_owned()]
            ),
        ],
    );
    Ok(())
}

#[tokio::test]
async fn an_existing_descendant_link_rejects_a_different_relationship() -> R {
    let a = app().await?;
    let (row, _, _) = shared_with_evidence(&a).await?;
    let member = row["id"].as_str().expect("shared member ID");
    let uri = format!("/profiles/alex/family/{member}/descendants");
    let body = json!({"profile": "sam", "relationship":"GGRFTH"});
    for _ in 0..2 {
        assert_eq!(
            send(&a, "alex", "POST", &uri, Some(body.clone())).await?.0,
            StatusCode::NO_CONTENT
        );
    }
    let (status, response) = send(
        &a,
        "alex",
        "POST",
        &uri,
        Some(json!({"profile":"sam", "relationship":"GGRMTH", "editor":true})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    let (_, family) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    assert_eq!(family["items"][0]["relationship"], "GGRFTH");
    assert_eq!(family["items"][0]["can_edit_shared"], false);
    assert_eq!(family["items"].as_array().expect("descendant links").len(), 1);
    Ok(())
}

#[tokio::test]
async fn the_reviewer_can_retry_an_accepted_evidence_detach_through_http() -> R {
    use ownhealth_core::review::{self, ReviewItemIn};

    ownhealth_mcp::register();
    let a = app().await?;
    let (row, doc, _) = shared_with_evidence(&a).await?;
    let link: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let alex = a.family.profile("alex");
    let mut conn = a.db.pool.acquire().await?;
    let item = review::create_item(
        &mut conn,
        &ReviewItemIn {
            kind: review::MCP_CHANGE_KIND.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            payload: json!({
                "draft": {
                    "record_kind":"family_member", "op":"correct",
                    "target":{"id":link,"version":"fictional proposal version"},
                    "reason":"Fictional register cleanup",
                    "fields":{"detach_document_ids":[doc]},
                },
                "category":"read:records", "sensitive":false, "manage":false, "checks":[],
                "previous_fields":{}, "required_documents":[doc],
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let item = review::get_item(&mut conn, item).await?.expect("review proposal");
    drop(conn);

    let family_route = format!("/profiles/alex/family/{link}");
    let (status, _) = send(&a, "alex", "PUT", &family_route, Some(json!({
        "relationship":"GGRFTH", "deceased":true, "detach_document_ids":[doc], "shared_revision":row["shared_revision"],
    }))).await?;
    assert_eq!(status, StatusCode::OK);
    let mut conn = a.db.pool.acquire().await?;
    review::mark_mcp_change_accepted(&mut conn, &item, a.family.user("alex"), &[link]).await?;
    drop(conn);

    let uri = format!("/review/{}/accept", item.id);
    let (status, receipt) = send(&a, "alex", "POST", &uri, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt, json!({"id":item.id, "status":"accepted", "result_ids":[link]}));
    assert_eq!(
        send(&a, "alex", "GET", &format!("{family_route}/documents/{doc}"), None)
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    let item_path = format!("/review/{}", item.id);
    let (status, shown) = send(&a, "alex", "GET", &item_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["status"], "accepted");
    assert_eq!(shown["result_ids"], json!([link]));
    assert_eq!(send(&a, "alex", "DELETE", &family_route, None).await?.0, StatusCode::OK);
    assert_eq!(
        send(&a, "alex", "GET", &item_path, None).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&a, "alex", "POST", &uri, Some(json!({}))).await?.0,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn staging_evidence_waits_for_profile_deletion_before_retaining_bytes() -> R {
    use std::time::Duration;

    let a = app().await?;
    let profile = a.family.profile("alex");
    let request = evidence_request(&a, "/profiles/alex/family/evidence", Body::from(evidence_body())).await?;
    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let router = ownhealth_api::router().with_state(a.rt.clone());
    let mut upload = tokio::spawn(router.oneshot(request));
    tokio::select! {
        result = &mut upload => anyhow::bail!("staged upload completed ahead of deletion: {}", result??.status()),
        waiting = wait_for_profile_lock_wait(&a.db.pool, blocker) => waiting?,
    }
    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), upload).await???.status(),
        StatusCode::NOT_FOUND
    );
    let keys: i64 = sqlx::query_scalar("select count(*) from pending_key where wrapped_dek is not null")
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(keys, 0);
    Ok(())
}

async fn open_detach_proposal(a: &App, link: Uuid, doc: Uuid) -> anyhow::Result<Uuid> {
    use ownhealth_auth::tokens::{TokenIn, create_token};
    use ownhealth_core::access::review_mcp_principal;
    use ownhealth_core::review::{self, ReviewItemIn};

    let alex = a.family.profile("alex");
    let mut conn = a.db.pool.acquire().await?;
    let token = create_token(
        &mut conn,
        &TokenIn {
            user_id: a.family.user("alex"),
            label: "detach-proposal",
            scopes: vec!["read:records".into(), "write:propose".into()],
            profile_ids: vec![alex],
            default_profile: Some(alex),
            days: 7,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    let proposer = review_mcp_principal(&mut conn, token.id)
        .await?
        .expect("proposing principal");
    let row = family::get(&mut conn, link).await?.expect("shared member");
    let revision = row.ancestor_revision.expect("shared revision");
    let version = ownhealth_mcp::v2_contract::record_version(
        &a.rt.settings.secret_key,
        &proposer,
        &format!("family_member_{link}"),
        revision,
    );
    let item = review::create_item(
        &mut conn,
        &ReviewItemIn {
            kind: review::MCP_CHANGE_KIND.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            proposed_by_token: Some(token.id),
            payload: json!({
                "draft": {
                    "record_kind": "family_member",
                    "op": "correct",
                    "target": {"id": link, "version": version},
                    "reason": "Fictional register cleanup",
                    "fields": {"detach_document_ids": [doc]},
                },
                "category": "read:records",
                "sensitive": false,
                "manage": false,
                "checks": [],
                "previous_fields": {},
                "required_documents": [doc],
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    Ok(item)
}

async fn wait_for_any_lock_wait(pool: &sqlx::PgPool, blocker_pid: i32) -> R {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity              where wait_event_type = 'Lock'                and $1 = any(pg_blocking_pids(pid))",
        )
        .bind(blocker_pid)
        .fetch_one(pool)
        .await?;
        if blocked > 0 {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for lock wait behind pid {blocker_pid}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn overlapping_http_approvals_of_open_evidence_detach_all_receive_receipt() -> R {
    use ownhealth_core::access::Principal;

    ownhealth_mcp::register();
    let a = app().await?;
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    let (row, doc, _) = shared_with_evidence(&a).await?;
    let link: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let item_id = open_detach_proposal(&a, link, doc).await?;
    let profile = a.family.profile("alex");
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);
    let uri = format!("/review/{item_id}/accept");

    // Lock profile first and then document ACCESS EXCLUSIVE in tx_a:
    // - With the lock-before-check fix, the follow-up HTTP request reads the open proposal and then
    //   blocks on profile FOR NO KEY UPDATE; after tx_a commits, it re-reads the committed status.
    // - Without the fix, the follow-up HTTP request keeps its stale open snapshot and blocks on the
    //   document table inside opens_review_documents; after tx_a commits, the detached document fails
    //   the check with 404.
    let mut tx_a = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_one(&mut *tx_a)
        .await?;
    sqlx::query("lock table document in access exclusive mode")
        .execute(&mut *tx_a)
        .await?;

    let rt = a.rt.clone();
    let mut followup = tokio::spawn(async move { send_with_secret(rt, secret, "POST", &uri, Some(json!({}))).await });
    tokio::select! {
        result = &mut followup => anyhow::bail!("follow-up approval completed before first approval committed: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    let created = ownhealth_mcp::tools::change::accept_queued(&mut tx_a, &a.rt, &owner, item_id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(created, vec![link]);
    tx_a.commit().await?;

    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), followup).await???;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"id": item_id, "status": "accepted", "result_ids": [link]}));
    let (status, body) = send(&a, "alex", "GET", &format!("/review/{item_id}"), None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["result_ids"], json!([link]));
    Ok(())
}

#[tokio::test]
async fn approving_evidence_detach_while_deleting_descendant_profile_does_not_deadlock() -> R {
    use std::time::Duration;

    ownhealth_mcp::register();
    let a = app().await?;
    let (row, doc, _) = shared_with_evidence(&a).await?;
    let link: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let item_id = open_detach_proposal(&a, link, doc).await?;
    let profile = a.family.profile("alex");
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);

    // Hold the first lock delete_profile takes, wait for the concurrent approval to block behind it,
    // then run delete_profile (which deletes review_item rows) in the same transaction.
    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let rt = a.rt.clone();
    let uri = format!("/review/{item_id}/accept");
    let mut approve = tokio::spawn(async move { send_with_secret(rt, secret, "POST", &uri, Some(json!({}))).await });
    tokio::select! {
        result = &mut approve => anyhow::bail!("approval completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), approve).await???;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    Ok(())
}

#[tokio::test]
async fn accept_queued_while_deleting_descendant_profile_does_not_deadlock() -> R {
    use ownhealth_core::access::Principal;
    use std::time::Duration;

    ownhealth_mcp::register();
    let a = app().await?;
    let (row, doc, _) = shared_with_evidence(&a).await?;
    let link: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let item_id = open_detach_proposal(&a, link, doc).await?;
    let profile = a.family.profile("alex");
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);

    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let pool = a.db.pool.clone();
    let rt = a.rt.clone();
    let mut approve = tokio::spawn(async move {
        let mut tx2 = pool.begin().await?;
        let res = ownhealth_mcp::tools::change::accept_queued(&mut tx2, &rt, &owner, item_id, None).await;
        if res.is_ok() {
            tx2.commit().await?;
        }
        Ok::<_, anyhow::Error>(res)
    });
    tokio::select! {
        result = &mut approve => anyhow::bail!("accept_queued completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    let res = tokio::time::timeout(Duration::from_secs(5), approve).await???;
    assert!(
        matches!(
            res,
            Err(ownhealth_mcp::tools::Fail::Core(ownhealth_core::Error::NotFound(_)))
        ),
        "expected NotFound after profile deletion, got {res:?}"
    );
    Ok(())
}

#[tokio::test]
async fn approving_fhir_family_item_while_deleting_profile_does_not_deadlock() -> R {
    use ownhealth_core::review::{self, ReviewItemIn};
    use std::time::Duration;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let reviewer = a.family.user("alex");
    let mut conn = a.db.pool.acquire().await?;
    let item_id = review::create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            payload: json!({
                "projection": "family_member",
                "member": {
                    "profile_id": profile,
                    "relationship": "FTH",
                    "born_year": 1930,
                    "deceased": true,
                    "death_age": 75,
                    "fhir": {
                        "resourceType": "FamilyMemberHistory",
                        "id": "synthetic-fhir-lock-order",
                        "status": "completed",
                        "patient": {"reference": "Patient/alex-rivera"},
                        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]},
                        "bornDate": "1930",
                        "deceasedAge": {"value": 75, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"}
                    }
                },
                "src": {
                    "profile_id": profile,
                    "kind": "fhir_import",
                    "actor_kind": "user",
                    "actor_id": reviewer,
                    "label": "Synthetic FHIR import",
                    "import_ref": "urn:labnorte/FamilyMemberHistory/synthetic-fhir-lock-order"
                },
                "resource_type": "FamilyMemberHistory",
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(conn);

    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let pool = a.db.pool.clone();
    let mut approve = tokio::spawn(async move {
        let mut tx2 = pool.begin().await?;
        let res = review::accept(&mut tx2, item_id, reviewer, None).await;
        if res.is_ok() {
            tx2.commit().await?;
        }
        Ok::<_, anyhow::Error>(res)
    });
    tokio::select! {
        result = &mut approve => anyhow::bail!("FHIR family approval completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    let res = tokio::time::timeout(Duration::from_secs(5), approve).await???;
    assert!(
        matches!(res, Err(ownhealth_core::Error::Review(_))),
        "expected Review not-found error after profile deletion, got {res:?}"
    );
    Ok(())
}

#[tokio::test]
async fn approving_gedcom_proposal_while_deleting_profile_does_not_deadlock() -> R {
    use ownhealth_core::review::{self, ReviewItemIn};
    use std::time::Duration;

    let a = app().await?;
    let profile = a.family.profile("alex");
    let reviewer = a.family.user("alex");
    let mut conn = a.db.pool.acquire().await?;
    let item_id = review::create_item(
        &mut conn,
        &ReviewItemIn {
            kind: ownhealth_core::gedcom::KIND.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            payload: json!({
                "relationship": "GGRFTH",
                "sex_at_birth": "male",
                "born_year": 1930,
                "deceased": true,
                "death_age": 75,
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(conn);

    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let pool = a.db.pool.clone();
    let mut approve = tokio::spawn(async move {
        let mut tx2 = pool.begin().await?;
        let res = review::accept(&mut tx2, item_id, reviewer, None).await;
        if res.is_ok() {
            tx2.commit().await?;
        }
        Ok::<_, anyhow::Error>(res)
    });
    tokio::select! {
        result = &mut approve => anyhow::bail!("GEDCOM proposal approval completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    let res = tokio::time::timeout(Duration::from_secs(5), approve).await???;
    assert!(
        matches!(res, Err(ownhealth_core::Error::Review(_))),
        "expected Review not-found error after profile deletion, got {res:?}"
    );
    Ok(())
}

#[tokio::test]
async fn approving_agent_proposal_while_deleting_profile_does_not_deadlock() -> R {
    use ownhealth_core::review::{self, ReviewItemIn};
    use std::time::Duration;

    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut conn = a.db.pool.acquire().await?;
    let item_id = review::create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            payload: json!({
                "kind": "observations",
                "payload": {},
                "rows": [{
                    "input": {"page": 1},
                    "observation": {
                        "profile_id": profile, "printed_name": "Ferritin", "printed_value": "9",
                        "alias_group": "ferritin", "derivation_version": "synthetic",
                        "effective_at": "2026-11-03T00:00:00Z"
                    }
                }]
            }),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let secret = create_session(&mut conn, a.family.user("alex"), None, None, "passkey").await?;
    drop(conn);

    // Hold the first lock delete_profile takes and wait for the approval to queue behind it. An
    // approval that already holds the proposal row would make delete_profile fail with 40P01.
    let mut tx = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;

    let rt = a.rt.clone();
    let uri = format!("/review/{item_id}/accept");
    let mut approve = tokio::spawn(async move { send_with_secret(rt, secret, "POST", &uri, Some(json!({}))).await });
    tokio::select! {
        result = &mut approve => anyhow::bail!("approval completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx, profile).await?;
    tx.commit().await?;

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), approve).await???;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    Ok(())
}

#[tokio::test]
async fn approving_family_item_and_held_fhir_condition_on_same_profile_does_not_deadlock() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document, mark_reviewed_ingest};
    use ownhealth_core::review;
    use ownhealth_ingest_structured::fhir::import_fhir;
    use std::time::Duration;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let reviewer = a.family.user("alex");
    let household = a.family.household_id;

    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "fullUrl": "urn:labnorte:Patient/alex-rivera",
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"family": "Rivera", "given": ["Alex"]}],
                    "birthDate": "1986-04-12"
                }
            },
            {
                "fullUrl": "urn:labnorte:Condition/synthetic-cond-lock-order",
                "resource": {
                    "resourceType": "Condition",
                    "id": "synthetic-cond-lock-order",
                    "clinicalStatus": {
                        "coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]
                    },
                    "code": {"text": "Synthetic seasonal rhinitis"},
                    "subject": {"reference": "Patient/alex-rivera"}
                }
            },
            {
                "fullUrl": "urn:labnorte:FamilyMemberHistory/synthetic-fam-lock-order",
                "resource": {
                    "resourceType": "FamilyMemberHistory",
                    "id": "synthetic-fam-lock-order",
                    "status": "completed",
                    "patient": {"reference": "Patient/alex-rivera"},
                    "relationship": {
                        "coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]
                    },
                    "bornDate": "1930",
                    "deceasedAge": {"value": 75, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"}
                }
            }
        ]
    });
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    let mut tx_setup = a.db.pool.begin().await?;
    let doc = create_document(
        &mut tx_setup,
        &NewDocument {
            filename: Some("lock-order-bundle.json"),
            channel: "fhir",
            ..NewDocument::upload(
                household,
                Some(profile),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    mark_reviewed_ingest(&mut tx_setup, doc.id).await?;
    import_fhir(&mut tx_setup, &a.rt.blobs, doc.id).await?;
    let items: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "select id, kind, payload->>'projection' from review_item where document_id = $1 and status = 'open'",
    )
    .bind(doc.id)
    .fetch_all(&mut *tx_setup)
    .await?;
    tx_setup.commit().await?;

    let fam_item = items
        .iter()
        .find(|(_, kind, proj)| kind == "fhir_unmapped" && proj.as_deref() == Some("family_member"))
        .map(|(id, _, _)| *id)
        .ok_or_else(|| anyhow::anyhow!("missing held family item: {items:?}"))?;
    let cond_item = items
        .iter()
        .find(|(_, kind, proj)| kind == "fhir_unmapped" && proj.as_deref() == Some("record"))
        .map(|(id, _, _)| *id)
        .ok_or_else(|| anyhow::anyhow!("missing held condition item: {items:?}"))?;

    // Hold profile FOR NO KEY UPDATE in tx_fam (as family approval does first), then start the
    // held FHIR Condition approval concurrently. If Condition approval takes lock_versions before
    // locking profile, it will hold lock_versions and block on profile FOR SHARE inside
    // reviewed_version, deadlocking when tx_fam calls review::accept -> lock_versions.
    let mut tx_fam = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_one(&mut *tx_fam)
        .await?;

    let pool = a.db.pool.clone();
    let mut approve_cond = tokio::spawn(async move {
        let mut tx_cond = pool.begin().await?;
        let ids = review::accept(&mut tx_cond, cond_item, reviewer, None).await?;
        tx_cond.commit().await?;
        Ok::<_, anyhow::Error>(ids)
    });
    tokio::select! {
        result = &mut approve_cond => anyhow::bail!("Condition approval completed ahead of profile lock: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    let fam_ids = review::accept(&mut tx_fam, fam_item, reviewer, None).await?;
    tx_fam.commit().await?;
    assert_eq!(fam_ids.len(), 1);

    let cond_ids = tokio::time::timeout(Duration::from_secs(5), approve_cond).await???;
    assert_eq!(cond_ids.len(), 1);
    Ok(())
}

#[tokio::test]
async fn importing_fhir_file_while_deleting_profile_does_not_deadlock() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::fhir::import_fhir;
    use std::time::Duration;

    let a = app().await?;
    let profile = a.family.profile("alex");
    let household = a.family.household_id;

    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "fullUrl": "urn:labnorte:Patient/alex-rivera",
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"family": "Rivera", "given": ["Alex"]}],
                    "birthDate": "1986-04-12"
                }
            },
            {
                "fullUrl": "urn:labnorte:FamilyMemberHistory/synthetic-import-delete-order",
                "resource": {
                    "resourceType": "FamilyMemberHistory",
                    "id": "synthetic-import-delete-order",
                    "status": "completed",
                    "patient": {"reference": "Patient/alex-rivera"},
                    "relationship": {
                        "coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "FTH"}]
                    },
                    "bornDate": "1930",
                    "deceasedAge": {"value": 75, "unit": "yr", "system": "http://unitsofmeasure.org", "code": "a"}
                }
            }
        ]
    });
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    let mut tx_setup = a.db.pool.begin().await?;
    let doc = create_document(
        &mut tx_setup,
        &NewDocument {
            filename: Some("import-delete-order.json"),
            channel: "fhir",
            ..NewDocument::upload(
                household,
                Some(profile),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    tx_setup.commit().await?;

    let mut tx_del = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_one(&mut *tx_del)
        .await?;

    let pool = a.db.pool.clone();
    let blobs = a.rt.blobs.clone();
    let doc_id = doc.id;
    let mut import_task = tokio::spawn(async move {
        let mut tx_imp = pool.begin().await?;
        let res = import_fhir(&mut tx_imp, &blobs, doc_id).await;
        if res.is_ok() {
            tx_imp.commit().await?;
        }
        Ok::<_, anyhow::Error>(res)
    });
    tokio::select! {
        result = &mut import_task => anyhow::bail!("FHIR import completed ahead of profile deletion: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }

    ownhealth_auth::household::delete_profile(&mut tx_del, profile).await?;
    tx_del.commit().await?;

    let res = tokio::time::timeout(Duration::from_secs(5), import_task).await???;
    match res {
        Ok(summary) => assert_eq!(
            summary.reasons.get("not_assigned_or_retracted"),
            Some(&1),
            "expected skipped summary after profile deletion, got {summary:?}"
        ),
        Err(ownhealth_core::Error::NotFound(_)) => {}
        Err(other) => anyhow::bail!("expected skipped summary or NotFound after profile deletion, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_shared_edit_requires_the_revision_the_editor_saw() -> R {
    let a = app().await?;
    let (created, _, _) = shared_with_evidence(&a).await?;
    let id = created["id"].as_str().expect("member ID");
    let path = format!("/profiles/alex/family/{id}");
    let edit = json!({"relationship": "GGRFTH", "deceased": true, "notes": "New fictional register"});
    let result = send(&a, "alex", "PUT", &path, Some(edit.clone())).await?;
    assert_eq!(result.0, StatusCode::CONFLICT, "{}", result.1);
    assert_eq!(result.1["detail"]["code"], "stale_version");
    let mut explicit = edit;
    explicit["shared_revision"] = created["shared_revision"].clone();
    let (status, corrected) = send(&a, "alex", "PUT", &path, Some(explicit)).await?;
    assert_eq!(status, StatusCode::OK, "{corrected}");
    assert_eq!(corrected["notes"], "New fictional register");
    Ok(())
}

#[tokio::test]
async fn a_shared_correction_cites_its_source_on_the_editing_profile() -> R {
    let a = app().await?;
    let (doc, _, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let mut conn = a.db.pool.acquire().await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let row = family::list(&mut conn, alex, true)
        .await?
        .pop()
        .expect("shared ancestor");
    let old_src = row.src_id.clone();
    family::ancestors::link_descendant(
        &mut conn,
        &row,
        sam,
        "GGRFTH",
        false,
        a.family.user("alex"),
        &manual(sam),
    )
    .await?;
    let sam_link = family::list(&mut conn, sam, true).await?.pop().expect("Sam's link");
    let path = format!("/profiles/alex/family/{}", row.id);
    let (status, corrected) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(json!({
            "relationship":"GGRFTH", "deceased":true, "notes":"Manual correction to the fictional register",
            "shared_revision": row.ancestor_revision, "reason": "  Matched synthetic certificate TR-9  ",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{corrected}");
    assert_ne!(
        corrected["src"],
        json!(old_src),
        "the correction points to the original document"
    );
    let reason: String = sqlx::query_scalar("select reason from family_ancestor_revision where id = $1")
        .bind(serde_json::from_value::<Uuid>(corrected["shared_revision"].clone())?)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(reason, "Matched synthetic certificate TR-9");
    let new_src = corrected["src"].as_str().expect("new source");
    let source: (Uuid, String, Option<Uuid>) =
        sqlx::query_as("select profile_id, kind, document_id from src where id = $1")
            .bind(new_src)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(source, (alex, "manual".into(), None));
    let link_source: (String, Uuid) = sqlx::query_as(
        "select m.src_id, s.document_id from family_member m join src s on s.id = m.src_id where m.id = $1",
    )
    .bind(row.id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(
        link_source,
        (old_src, doc),
        "keep the originating link's document for retraction"
    );
    let (status, family) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    assert_eq!(status, StatusCode::OK, "{family}");
    let descendant = family["items"]
        .as_array()
        .expect("members")
        .iter()
        .find(|relative| relative["id"] == json!(sam_link.id))
        .expect("Sam's link");
    assert_eq!(descendant["notes"], "Manual correction to the fictional register");
    assert!(
        descendant["src"].is_null(),
        "restricted correction cited an unrelated link: {descendant}"
    );
    Ok(())
}

#[tokio::test]
async fn a_shared_revision_source_does_not_cite_a_later_relink() -> R {
    let a = app().await?;
    let (doc, _, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let mut conn = a.db.pool.acquire().await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let actor = a.family.user("alex");
    let original = family::list(&mut conn, alex, true)
        .await?
        .pop()
        .expect("shared relative");
    family::ancestors::link_descendant(&mut conn, &original, sam, "GGRFTH", false, actor, &manual(sam)).await?;
    let sam_id = family::list(&mut conn, sam, true).await?.pop().expect("Sam's link").id;
    let (_, corrected) = send(
        &a, "alex", "PUT", &format!("/profiles/alex/family/{}", original.id),
        Some(json!({"relationship":"GGRFTH", "deceased":true, "notes":"Synthetic correction", "shared_revision":original.ancestor_revision})),
    ).await?;
    let revision_source = corrected["src"].as_str().expect("revision source");
    // Sam edits the relative once Alex's own link is gone, so Sam relinks Alex.
    family::ancestors::set_editor(&mut conn, original.ancestor_id.expect("shared"), actor, sam, true).await?;
    family::retract(&mut conn, original.id, "synthetic relink fixture").await?;
    let sam_link = family::get(&mut conn, sam_id).await?.expect("remaining descendant");
    let sam_user = a.family.user("sam");
    family::ancestors::link_descendant(&mut conn, &sam_link, alex, "GGRFTH", false, sam_user, &manual(alex)).await?;
    let relink = family::list(&mut conn, alex, true).await?.pop().expect("relink").id;
    assert_ne!(original.id, relink);
    let resolved = ownhealth_core::provenance::resolve_src(&mut conn, revision_source)
        .await?
        .expect("known correction source");
    assert!(resolved.facts.iter().any(|fact| fact["id"] == json!(original.id)));
    assert!(
        resolved.facts.iter().all(|fact| fact["id"] != json!(relink)),
        "{:?}",
        resolved.facts
    );
    let status: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(status, "active");
    Ok(())
}

#[tokio::test]
async fn a_detail_read_overlapping_evidence_detach_gets_the_accepted_receipt() -> R {
    use ownhealth_core::access::Principal;

    ownhealth_mcp::register();
    let a = app().await?;
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);
    let (row, doc, _) = shared_with_evidence(&a).await?;
    let link: Uuid = row["id"].as_str().expect("shared member ID").parse()?;
    let item = open_detach_proposal(&a, link, doc).await?;
    let path = format!("/review/{item}");
    let owner = Principal::session(a.family.user("alex"), a.family.household_id);
    let mut approving = a.db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(a.family.profile("alex"))
        .fetch_one(&mut *approving)
        .await?;
    sqlx::query("lock table document in access exclusive mode")
        .execute(&mut *approving)
        .await?;
    let rt = a.rt.clone();
    let mut read = tokio::spawn(async move { send_with_secret(rt, secret, "GET", &path, None).await });
    tokio::select! {
        result = &mut read => anyhow::bail!("detail read finished before approval: {:?}", result?),
        waiting = wait_for_any_lock_wait(&a.db.pool, blocker) => waiting?,
    }
    ownhealth_mcp::tools::change::accept_queued(&mut approving, &a.rt, &owner, item, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    approving.commit().await?;
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), read).await???;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "accepted");
    assert_eq!(body["result_ids"], json!([link]));
    Ok(())
}

#[tokio::test]
async fn closing_a_shared_ancestors_creator_revokes_editor_grants_and_keeps_the_links() -> R {
    let a = app().await?;
    let (_, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let alex = a.family.profile("alex");
    let sam = a.family.profile("sam");
    let alex_user = a.family.user("alex");
    let sam_user = a.family.user("sam");
    let mut tx = a.db.pool.begin().await?;
    let row = family::list(&mut tx, alex, true).await?.pop().expect("Alex's relative");
    family::ancestors::link_descendant(&mut tx, &row, sam, "GGRFTH", false, alex_user, &manual(sam)).await?;
    family::ancestors::set_editor(&mut tx, ancestor, alex_user, sam, true).await?;
    for profile in [alex, a.family.profile("carmen")] {
        set_grant(&mut tx, sam_user, profile, "guardian", None, Some(alex_user), None).await?;
    }
    assert!(family::ancestors::can_edit(&mut tx, ancestor, sam_user).await?);
    ownhealth_auth::household::delete_account(&mut tx, alex_user).await?;
    let grants: i64 = sqlx::query_scalar("select count(*) from family_ancestor_editor where ancestor_id = $1")
        .bind(ancestor)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(grants, 0);
    assert!(!family::ancestors::can_edit(&mut tx, ancestor, sam_user).await?);
    assert_eq!(family::list(&mut tx, sam, true).await?[0].ancestor_id, Some(ancestor));
    assert_eq!(family::list(&mut tx, alex, true).await?[0].ancestor_id, Some(ancestor));
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn a_living_pedigree_edit_clears_omitted_death_details() -> R {
    let a = app().await?;
    let collection = "/profiles/alex/family";
    let (status, added) = send(
        &a,
        "alex",
        "POST",
        collection,
        Some(json!({"relationship": "GGRFTH", "death_date": "1948-02", "death_place": "Fictional cemetery"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let path = format!("{collection}/{}", added["id"].as_str().expect("relative id"));
    let (status, corrected) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(json!({"relationship": "GGRFTH", "deceased": true, "notes": "Fictional register"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{corrected}");
    assert_eq!(corrected["death_date"], "1948-02");
    assert_eq!(corrected["death_precision"], "month");
    assert_eq!(corrected["death_place"], "Fictional cemetery");

    let path = format!("{collection}/{}", corrected["id"].as_str().expect("corrected id"));
    let (status, living) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(json!({"relationship": "GGRFTH", "deceased": false, "death_age": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{living}");
    assert_eq!(living["deceased"], false);
    for field in ["death_age", "death_precision", "death_date", "death_place"] {
        assert!(living[field].is_null(), "{living}");
    }
    Ok(())
}

#[tokio::test]
async fn marking_a_moved_fhir_relative_living_creates_a_local_entry() -> R {
    let a = app().await?;
    let (doc, _, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let_alex_import_for_sam(&a).await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;
    accept_moved_family_item(&a, "alex", doc, json!({"deceased": false})).await?;
    let mut conn = a.db.pool.acquire().await?;
    let members = family::list(&mut conn, a.family.profile("sam"), true).await?;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].ancestor_id, None);
    assert!(!members[0].deceased);
    assert_eq!(members[0].death_date, None);
    Ok(())
}

/// A draft made against an older shared revision gets `stale_version`, even when its fields no
/// longer fit the dates the newer revision holds: the revision is checked before the merge.
#[tokio::test]
async fn a_stale_shared_draft_gets_stale_version_before_its_dates_are_merged() -> R {
    let a = app().await?;
    let (status, created) = send(
        &a,
        "alex",
        "POST",
        "/profiles/alex/family",
        Some(json!({"relationship":"GGRFTH", "shared":true, "deceased":true,
            "born_date":"1900-03-01", "death_date":"1970-06-01"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["death_age"], 70, "{created}");
    let first = created["shared_revision"].clone();
    let path = format!("/profiles/alex/family/{}", created["id"].as_str().expect("member ID"));
    let (status, moved) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(json!({"relationship":"GGRFTH", "deceased":true, "death_date":"1971-06-01", "shared_revision": first})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let (status, stale) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(json!({"relationship":"GGRFTH", "deceased":true, "death_age":70, "shared_revision": first})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["detail"]["code"], "stale_version", "{stale}");
    Ok(())
}

/// Two descendants' profiles correct one shared relative at once. The one that loses the race
/// under the ancestor lock gets `stale_version`, the answer the editor reopens on.
#[tokio::test]
async fn a_shared_correction_that_loses_the_race_gets_stale_version() -> R {
    let a = app().await?;
    let (created, _, _) = shared_with_evidence(&a).await?;
    share_with_sam_as_editor(&a, &created).await?;
    let sam = a.family.profile("sam");
    let mut conn = a.db.pool.acquire().await?;
    let sam_link = family::list(&mut conn, sam, true).await?.pop().expect("Sam's link");
    drop(conn);
    let ancestor = sam_link.ancestor_id.expect("shared");

    let mut winner = a.db.pool.begin().await?;
    sqlx::query("select 1 from family_ancestor where id = $1 for no key update")
        .bind(ancestor)
        .execute(&mut *winner)
        .await?;
    let path = format!("/profiles/alex/family/{}", created["id"].as_str().expect("member ID"));
    let loser = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(
            json!({"relationship":"GGRFTH", "deceased":true, "notes":"Alex's fictional correction",
            "shared_revision": created["shared_revision"]}),
        ),
    );
    let race = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and act.datname = current_database()",
            )
            .fetch_one(&a.db.pool)
            .await?;
            if waiting > 0 {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "Alex's correction never waited on the ancestor"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let mut correction = family::MemberIn::new(sam, "GGRFTH");
        correction.deceased = true;
        correction.notes = Some("Sam's fictional correction".into());
        family::ancestors::correct_from(
            &mut winner,
            &sam_link,
            &correction,
            a.family.user("sam"),
            &manual(sam),
            "corrected",
            ownhealth_core::family::ancestors::ReceivedIssuer::File,
        )
        .await?;
        winner.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (lost, won) = tokio::join!(loser, race);
    won?;
    let (status, body) = lost?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "stale_version", "{body}");
    let notes: Option<String> = sqlx::query_scalar(
        "select r.facts->>'notes' from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id \
         where a.id = $1",
    )
    .bind(ancestor)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(notes.as_deref(), Some("Sam's fictional correction"));
    Ok(())
}

/// The creator edits while they can write a profile that links the relative. Withdrawing their own
/// link keeps the right through Lucía, whom Alex guards; losing write access to her ends it.
#[tokio::test]
async fn a_creator_edits_through_any_linked_profile_they_can_write_and_no_other() -> R {
    let a = app().await?;
    let (created, _, _) = shared_with_evidence(&a).await?;
    let member = created["id"].as_str().expect("member ID");
    // Lucía has no account, so the route cannot link her; Alex holds her profile as guardian.
    let lucia = a.family.profile("lucia");
    let mut conn = a.db.pool.acquire().await?;
    let alex_link = family::get(&mut conn, Uuid::parse_str(member)?)
        .await?
        .expect("Alex's link");
    family::ancestors::link_descendant(
        &mut conn,
        &alex_link,
        lucia,
        "GGRFTH",
        false,
        a.family.user("alex"),
        &manual(lucia),
    )
    .await?;
    drop(conn);
    let (status, gone) = send(&a, "alex", "DELETE", &format!("/profiles/alex/family/{member}"), None).await?;
    assert_eq!(status, StatusCode::OK, "{gone}");
    let link = lucia_link(&a).await?;
    let path = format!("/profiles/lucia/family/{}", link["id"].as_str().expect("Lucía's link"));
    let (status, corrected) = send(
        &a,
        "alex",
        "PUT",
        &path,
        Some(
            json!({"relationship":"GGRFTH", "deceased":true, "notes":"Through Lucía's link",
            "shared_revision": link["shared_revision"]}),
        ),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the creator corrects through a profile he guards: {corrected}"
    );

    // Alex keeps reading Lucía's records but can no longer write them.
    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(lucia)
        .execute(&a.db.pool)
        .await?;
    let ancestor: Uuid = sqlx::query_scalar("select ancestor_id from family_member where id = $1")
        .bind(Uuid::parse_str(member)?)
        .fetch_one(&a.db.pool)
        .await?;
    assert!(
        !family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, a.family.user("alex")).await?,
        "the creator still edits with no writable linked profile"
    );
    Ok(())
}

/// A shared relative Alex created on Lucía's profile and shared with Sam. Alex can read Sam's
/// records but not write them.
async fn created_on_lucia_and_shared_with_sam(a: &App) -> anyhow::Result<Uuid> {
    let lucia = a.family.profile("lucia");
    let sam = a.family.profile("sam");
    let alex = a.family.user("alex");
    let mut conn = a.db.pool.acquire().await?;
    let mut relative = MemberIn::new(lucia, "GGRFTH");
    relative.deceased = true;
    relative.notes = Some("Fictional register".into());
    let created = family::ancestors::create(
        &mut conn,
        &relative,
        &manual(lucia),
        "person",
        Some(alex),
        ownhealth_core::family::ancestors::ReceivedIssuer::File,
    )
    .await?;
    let link = family::get(&mut conn, created.id).await?.expect("Lucía's link");
    family::ancestors::link_descendant(&mut conn, &link, sam, "GGRFTH", false, alex, &manual(sam)).await?;
    Ok(link.ancestor_id.expect("shared"))
}

/// Deleting the profile the relative was created on does not hand its creator the relative through
/// the recipient's link, which is now the oldest one left.
#[tokio::test]
async fn deleting_the_creation_profile_leaves_its_creator_no_edit_or_grant_rights() -> R {
    let a = app().await?;
    let ancestor = created_on_lucia_and_shared_with_sam(&a).await?;
    let alex = a.family.user("alex");
    let mut tx = a.db.pool.begin().await?;
    assert!(family::ancestors::can_edit(&mut tx, ancestor, alex).await?);
    ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("lucia")).await?;
    assert!(
        !family::ancestors::can_edit(&mut tx, ancestor, alex).await?,
        "the creator edits through Sam's link, which he cannot write"
    );
    let granted = family::ancestors::set_editor(&mut tx, ancestor, alex, a.family.profile("sam"), true).await;
    assert!(granted.is_err(), "the creator handed out editing through Sam's link");
    tx.rollback().await?;
    Ok(())
}

/// The state a move of the relative from one dependent's profile to another leaves: the link on
/// Lucía withdrawn, a link on Carmen, nothing pending. Alex guards both, so he still edits it.
#[tokio::test]
async fn a_creator_who_guards_the_destination_of_a_move_between_dependents_still_edits() -> R {
    let a = app().await?;
    let ancestor = created_on_lucia_and_shared_with_sam(&a).await?;
    let alex = a.family.user("alex");
    let carmen = a.family.profile("carmen");
    let mut conn = a.db.pool.acquire().await?;
    set_grant(&mut conn, alex, carmen, "guardian", None, None, None).await?;
    let lucia_link = family::list(&mut conn, a.family.profile("lucia"), true)
        .await?
        .pop()
        .expect("Lucía's link");
    family::ancestors::link_descendant(&mut conn, &lucia_link, carmen, "GGRFTH", false, alex, &manual(carmen)).await?;
    family::retract(&mut conn, lucia_link.id, "moved to Carmen").await?;
    assert!(
        family::ancestors::can_edit(&mut conn, ancestor, alex).await?,
        "the creator lost the relative although he guards Carmen, who links it"
    );
    Ok(())
}

/// A file moved from Alex to Lucía, who already links the relative, settles on Lucía's own link.
/// Moving it on to Sam withdraws no link, so the link the first move withdrew from Alex gives nobody
/// the relative back: once Alex can only view Lucía's profile, he neither edits the relative nor
/// keeps his editor grant.
#[tokio::test]
async fn a_second_move_of_a_settled_file_holds_nothing_through_the_first_moves_link() -> R {
    let a = app().await?;
    let (doc, existing) = fhir_bundle_shared_with_lucia(&a).await?;
    let ancestor = existing.ancestor_id.expect("shared relative");
    let (alex, lucia) = (a.family.user("alex"), a.family.profile("lucia"));
    match_fhir_patient(&a, lucia).await?;
    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    let moves = "select count(*) from family_ancestor_document_move where document_id = $1 and not pending";
    assert_eq!(
        count(&a, moves, doc).await?,
        1,
        "the first move settled on Lucía's link"
    );

    let_alex_import_for_sam(&a).await?;
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": "sam"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = "select count(*) from family_ancestor_document_move where document_id = $1 and pending";
    assert_eq!(count(&a, pending, doc).await?, 1);
    let editors = "select count(*) from family_ancestor_editor where ancestor_id = $1";
    assert_eq!(
        count(&a, editors, ancestor).await?,
        0,
        "Alex kept his grant through his old link"
    );

    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(alex)
        .bind(lucia)
        .execute(&a.db.pool)
        .await?;
    assert!(
        !family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, alex).await?,
        "the creator edits through the link the first, settled move withdrew"
    );
    Ok(())
}

/// A move already pending when migration 1392 adds `taken_member_id` does not record which link it
/// withdrew. The migration does not guess one, so the move gives nobody a hold until an editor
/// reconciles it: the creator, whose own link left with the file, no longer edits through it.
#[tokio::test]
async fn a_move_pending_before_1392_holds_the_relative_for_nobody() -> R {
    let a = app().await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let alex = a.family.user("alex");
    let_alex_import_for_sam(&a).await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;
    let pending = "select count(*) from family_ancestor_document_move where document_id = $1 and pending";
    assert_eq!(count(&a, pending, doc).await?, 1);
    assert!(
        family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, alex).await?,
        "the move holds the relative through the link it withdrew"
    );

    // The database as 1391 left it, then the upgrade.
    sqlx::raw_sql(
        "alter table family_ancestor_document_move drop column taken_member_id;
         delete from schema_migrations where version = 1392",
    )
    .execute(&a.db.pool)
    .await?;
    let applied = ownhealth_core::migrate::migrate(&a.db.pool, &ownhealth_core::migrate::embedded()?).await?;
    assert_eq!(applied, vec![1392]);
    let taken: Option<Uuid> =
        sqlx::query_scalar("select taken_member_id from family_ancestor_document_move where document_id = $1")
            .bind(doc)
            .fetch_one(&a.db.pool)
            .await?;
    assert_eq!(taken, None, "the upgrade guessed the withdrawn link");
    assert!(
        !family::ancestors::can_edit(&mut *a.db.pool.acquire().await?, ancestor, alex).await?,
        "an upgraded pending move still holds the relative"
    );
    Ok(())
}

async fn lucia_link(a: &App) -> anyhow::Result<Value> {
    let (status, family) = send(a, "alex", "GET", "/profiles/lucia/family", None).await?;
    anyhow::ensure!(status == StatusCode::OK, "{family}");
    Ok(family["items"][0].clone())
}

/// A shared relative created on Alex's profile, with one correction already made to it.
async fn corrected_ancestor(
    a: &App,
    received: &MemberIn,
    corrected: &MemberIn,
) -> anyhow::Result<(Uuid, ownhealth_core::access::Permission)> {
    let alex = a.family.profile("alex");
    let user = a.family.user("alex");
    let mut conn = a.db.pool.acquire().await?;
    let created = family::ancestors::create(
        &mut conn,
        received,
        &manual(alex),
        "person",
        Some(user),
        ownhealth_core::family::ancestors::ReceivedIssuer::File,
    )
    .await?;
    let row = family::list(&mut conn, alex, true)
        .await?
        .into_iter()
        .find(|row| row.id == created.id)
        .expect("shared link");
    family::ancestors::correct(&mut conn, &row, corrected, user).await?;
    let principal = ownhealth_core::access::Principal::session(user, a.family.household_id);
    let perm = ownhealth_core::access::effective_permission(&mut conn, &principal, alex).await?;
    Ok((row.ancestor_id.expect("shared"), perm))
}

async fn review_move(
    a: &App,
    ancestor: Uuid,
    perm: &ownhealth_core::access::Permission,
    received: &MemberIn,
    reviewed: &MemberIn,
) -> ownhealth_core::Result<Option<Uuid>> {
    let alex = a.family.profile("alex");
    let user = a.family.user("alex");
    let mut conn = a.db.pool.acquire().await.map_err(ownhealth_core::Error::from)?;
    let source = SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    };
    // The import hands both versions over normalized.
    let (received, reviewed) = (received.clone().normalized()?, reviewed.clone().normalized()?);
    family::ancestors::relink_document_move(
        &mut conn,
        ancestor,
        &reviewed,
        &source,
        "person",
        Some((perm, user)),
        Some(&received),
        ownhealth_core::family::ancestors::ReceivedIssuer::File,
    )
    .await
}

async fn latest_facts(a: &App, ancestor: Uuid) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar(
        "select r.facts from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id where a.id = $1",
    )
    .bind(ancestor)
    .fetch_one(&a.db.pool)
    .await?)
}

fn shared_grandfather(conditions: Vec<FamilyCondition>) -> MemberIn {
    let mut m = MemberIn::new(Uuid::nil(), "GGRFTH");
    m.deceased = true;
    m.conditions = conditions;
    m
}

/// A move review that changes one condition keeps an earlier shared correction to another one.
#[tokio::test]
async fn a_move_review_keeps_an_earlier_correction_to_another_condition() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let t2d_at = |age| FamilyCondition {
        kind: "t2d".into(),
        ..mi_at(age)
    };
    let with = |conditions| MemberIn {
        profile_id: alex,
        ..shared_grandfather(conditions)
    };
    let received = with(vec![mi_at(50), t2d_at(10)]);
    let (ancestor, perm) = corrected_ancestor(&a, &received, &with(vec![mi_at(50), t2d_at(12)])).await?;
    review_move(&a, ancestor, &perm, &received, &with(vec![mi_at(51), t2d_at(10)])).await?;
    let facts = latest_facts(&a, ancestor).await?;
    let onsets: Vec<(String, i64)> = facts["conditions"]
        .as_array()
        .expect("conditions")
        .iter()
        .map(|c| {
            (
                c["kind"].as_str().unwrap_or_default().to_owned(),
                c["onset_age"].as_i64().unwrap_or(-1),
            )
        })
        .collect();
    assert_eq!(onsets, vec![("mi".into(), 51), ("t2d".into(), 12)], "{facts}");
    Ok(())
}

/// The reviewer changes a birth date the shared record refined since the file arrived: the two
/// cannot both hold, so the review says so instead of failing on a date and precision that clash.
#[tokio::test]
async fn a_move_review_reports_a_birth_date_conflict_instead_of_an_invalid_date() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = |date: &str| MemberIn {
        profile_id: alex,
        born_date: Some(date.into()),
        ..shared_grandfather(Vec::new())
    };
    let (ancestor, perm) = corrected_ancestor(&a, &born("1900"), &born("1900-05")).await?;
    let result = review_move(&a, ancestor, &perm, &born("1900"), &born("1901")).await;
    assert!(
        matches!(result, Err(ownhealth_core::Error::Review(_))),
        "expected a review conflict, got {result:?}"
    );
    let facts = latest_facts(&a, ancestor).await?;
    assert_eq!(facts["born_date"], "1900-05", "{facts}");

    // Without a refinement in between, the reviewer's date and its precision apply together.
    let (ancestor, perm) = corrected_ancestor(&a, &born("1900"), &born("1900")).await?;
    review_move(&a, ancestor, &perm, &born("1900"), &born("1901-05")).await?;
    let facts = latest_facts(&a, ancestor).await?;
    assert_eq!(
        (&facts["born_date"], &facts["born_precision"]),
        (&json!("1901-05"), &json!("month")),
        "{facts}"
    );
    Ok(())
}

/// Another editor changed the notes after the file arrived and the reviewer changed them too: the
/// review reports the conflict instead of writing over the other editor's notes.
#[tokio::test]
async fn a_move_review_reports_a_notes_conflict_instead_of_overwriting_a_correction() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let noted = |notes: &str| MemberIn {
        profile_id: alex,
        notes: Some(notes.into()),
        ..shared_grandfather(Vec::new())
    };
    let received = noted("Fictional register");
    let (ancestor, perm) = corrected_ancestor(&a, &received, &noted("Corrected by another editor")).await?;
    let result = review_move(&a, ancestor, &perm, &received, &noted("Corrected in review")).await;
    assert!(
        matches!(result, Err(ownhealth_core::Error::Review(_))),
        "expected a review conflict, got {result:?}"
    );
    let facts = latest_facts(&a, ancestor).await?;
    assert_eq!(facts["notes"], "Corrected by another editor", "{facts}");

    // When the shared notes still hold the file's text, the reviewer's notes apply.
    let (ancestor, perm) = corrected_ancestor(&a, &received, &received).await?;
    review_move(&a, ancestor, &perm, &received, &noted("Corrected in review")).await?;
    assert_eq!(latest_facts(&a, ancestor).await?["notes"], "Corrected in review");
    Ok(())
}

/// Another editor renamed an uncoded condition after the file arrived and the reviewer renamed it
/// differently: the review reports the conflict instead of keeping one condition twice.
#[tokio::test]
async fn a_move_review_reports_two_renames_of_one_condition_as_a_conflict() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let named = |text: &str| FamilyCondition {
        kind: "other".into(),
        text: Some(text.into()),
        code_system: None,
        code: None,
        onset_age: None,
        onset_approx: false,
        ..FamilyCondition::default()
    };
    let with = |conditions| MemberIn {
        profile_id: alex,
        ..shared_grandfather(conditions)
    };
    let received = with(vec![named("Fictional fever")]);
    let (ancestor, perm) = corrected_ancestor(&a, &received, &with(vec![named("Fictional ague")])).await?;
    let result = review_move(&a, ancestor, &perm, &received, &with(vec![named("Fictional chill")])).await;
    assert!(
        matches!(result, Err(ownhealth_core::Error::Review(_))),
        "expected a review conflict, got {result:?}"
    );
    let facts = latest_facts(&a, ancestor).await?;
    assert_eq!(facts["conditions"].as_array().map(Vec::len), Some(1), "{facts}");
    assert_eq!(facts["conditions"][0]["text"], "Fictional ague", "{facts}");
    Ok(())
}

/// Another editor recategorised an uncoded condition into the catalog's kind after the file arrived,
/// and the reviewer renamed the same entry within `other`: both replaced one condition, so the review
/// reports the conflict instead of keeping it twice.
#[tokio::test]
async fn a_move_review_reports_a_recategorised_condition_renamed_in_review_as_a_conflict() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let condition = |kind: &str, text: Option<&str>| FamilyCondition {
        kind: kind.into(),
        text: text.map(Into::into),
        code_system: None,
        code: None,
        onset_age: None,
        onset_approx: false,
        ..FamilyCondition::default()
    };
    let with = |conditions| MemberIn {
        profile_id: alex,
        ..shared_grandfather(conditions)
    };
    let received = with(vec![condition("other", Some("Fictional high pressure"))]);
    let recategorised = with(vec![condition("hypertension", None)]);
    let (ancestor, perm) = corrected_ancestor(&a, &received, &recategorised).await?;
    let renamed = with(vec![condition("other", Some("Fictional arterial pressure"))]);
    let result = review_move(&a, ancestor, &perm, &received, &renamed).await;
    assert!(
        matches!(result, Err(ownhealth_core::Error::Review(_))),
        "expected a review conflict, got {result:?}"
    );
    let facts = latest_facts(&a, ancestor).await?;
    assert_eq!(facts["conditions"].as_array().map(Vec::len), Some(1), "{facts}");
    assert_eq!(facts["conditions"][0]["kind"], "hypertension", "{facts}");
    Ok(())
}

/// The destination already holds a different shared relative from the same issuer and resource,
/// with other facts, so the moved file is queued to supersede it. Approving that must not correct
/// the destination's relative and drop the moved relative's pending move.
#[tokio::test]
async fn a_changed_fhir_move_onto_a_different_ancestor_changes_neither() -> R {
    use ownhealth_ingest_structured::fhir::import_fhir;

    let a = app().await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let target = a.family.profile("lucia");
    match_fhir_patient(&a, target).await?;
    let mut tx = a.db.pool.begin().await?;
    let other = copy_family_bundle(&a, &mut tx, doc, target, |bundle| {
        bundle["entry"][1]["resource"]["note"] = json!([{"text": "A different fictional register"}]);
    })
    .await?;
    assert_eq!(import_fhir(&mut tx, &a.rt.blobs, other).await?.accepted, 1);
    let existing = family::list(&mut tx, target, true).await?.pop().expect("first import");
    assert_ne!(existing.ancestor_id, Some(ancestor));
    tx.commit().await?;

    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    let item = moved_family_review(&a, doc).await?;
    let supersedes: Value = sqlx::query_scalar("select payload->'supersedes' from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(
        supersedes,
        json!(existing.id),
        "the move is queued to supersede Lucía's relative"
    );
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{item}/accept"),
        Some(json!({"edits": {}})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let mut conn = a.db.pool.acquire().await?;
    let rows = family::list(&mut conn, target, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].id, rows[0].ancestor_id, rows[0].ancestor_revision),
        (existing.id, existing.ancestor_id, existing.ancestor_revision),
        "Lucía's relative is unchanged"
    );
    let held: bool = sqlx::query_scalar(
        "select pending from family_ancestor_document_move where document_id = $1 and ancestor_id = $2",
    )
    .bind(doc)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?;
    assert!(held, "the moved relative's move still waits");
    Ok(())
}

/// The destination holds a local relative (no shared record) from the same issuer and resource,
/// with other facts, so the moved file is queued to supersede it. Approving that must not replace
/// the local relative and drop the moved relative's pending move.
#[tokio::test]
async fn a_changed_fhir_move_onto_a_local_relative_changes_neither() -> R {
    use ownhealth_ingest_structured::fhir::import_fhir;

    let a = app().await?;
    let (doc, ancestor, _, _, _) = imported_ancestor_with_evidence(&a).await?;
    let target = a.family.profile("lucia");
    match_fhir_patient(&a, target).await?;
    let mut tx = a.db.pool.begin().await?;
    let local = copy_family_bundle(&a, &mut tx, doc, target, |bundle| {
        let relative = &mut bundle["entry"][1]["resource"];
        relative["meta"] = json!({});
        relative["note"] = json!([{"text": "A local fictional register"}]);
    })
    .await?;
    assert_eq!(import_fhir(&mut tx, &a.rt.blobs, local).await?.accepted, 1);
    let existing = family::list(&mut tx, target, true).await?.pop().expect("local import");
    assert_eq!(existing.ancestor_id, None, "the first import is a local relative");
    tx.commit().await?;

    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    let item = moved_family_review(&a, doc).await?;
    let supersedes: Value = sqlx::query_scalar("select payload->'supersedes' from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(
        supersedes,
        json!(existing.id),
        "the move is queued to supersede the local relative"
    );
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{item}/accept"),
        Some(json!({"edits": {}})),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let mut conn = a.db.pool.acquire().await?;
    let rows = family::list(&mut conn, target, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].id, rows[0].ancestor_id),
        (existing.id, None),
        "the local relative is unchanged"
    );
    let held: bool = sqlx::query_scalar(
        "select pending from family_ancestor_document_move where document_id = $1 and ancestor_id = $2",
    )
    .bind(doc)
    .bind(ancestor)
    .fetch_one(&mut *conn)
    .await?;
    assert!(held, "the moved relative's move still waits");
    Ok(())
}

/// A relative first approved with edits keeps the resource its file sent. After the file moves to
/// another profile and the relative relinks there on its own, importing the unchanged file again is
/// a duplicate: it never queues a change that would replace the reviewer's saved facts.
#[tokio::test]
async fn an_unchanged_reimport_after_an_edited_approval_and_a_relinked_move_queues_nothing() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_ingest_structured::fhir::import_fhir;

    ownhealth_ingest_structured::register();
    let a = app().await?;
    let_alex_import_for_sam(&a).await?;
    let (alex, sam) = (a.family.profile("alex"), a.family.profile("sam"));
    // The bundle names someone the importer cannot match to Alex, so the relative waits in review.
    let bundle = serde_json::to_vec(&json!({
        "resourceType": "Bundle", "type": "collection", "id": "synthetic-edited-register",
        "entry": [
            {"resource": {"resourceType": "Patient", "id": "synthetic-holder",
                "name": [{"text": "Synthetic Holder"}], "birthDate": "1990-02-03"}},
            {"resource": {
                "resourceType": "FamilyMemberHistory", "id": "synthetic-edited-ancestor", "status": "completed",
                "patient": {"reference": "Patient/synthetic-holder"}, "deceasedDate": "1948",
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
                "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "shared"}]}
            }}
        ]
    }))?;
    let mut tx = a.db.pool.begin().await?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), &bundle)?;
    let doc = create_document(
        &mut tx,
        &NewDocument::upload(
            a.family.household_id,
            Some(alex),
            &sha,
            "application/fhir+json",
            bundle.len() as i64,
        ),
    )
    .await?
    .id;
    let summary = import_fhir(&mut tx, &a.rt.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    tx.commit().await?;
    let held = moved_family_review(&a, doc).await?;
    let notes = "Checked against a fictional parish register";
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/review/{held}/accept"),
        Some(json!({"edits": {"notes": notes}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = family::list(&mut *a.db.pool.acquire().await?, alex, true)
        .await?
        .pop()
        .expect("Alex's relative");
    let ancestor = first.ancestor_id.expect("a shared relative");

    // Sam's profile now matches the bundle's patient, so the move relinks without review.
    sqlx::query("update profile set display_name = 'Synthetic Holder', birth_date = '1990-02-03' where id = $1")
        .bind(sam)
        .execute(&a.db.pool)
        .await?;
    assign_family_bundle(&a, "alex", doc, "sam").await?;
    let moved = family::list(&mut *a.db.pool.acquire().await?, sam, true).await?;
    assert_eq!(moved.len(), 1);
    assert_eq!(
        moved[0].ancestor_id,
        Some(ancestor),
        "the move did not relink the relative"
    );
    // The relative keeps the resource the file sent, with the file as its source.
    let receipts: i64 = sqlx::query_scalar(
        "select count(*) from family_ancestor_revision r join src s on s.id = r.received_src_id
         where r.ancestor_id = $1 and r.received_fhir is not null and s.document_id = $2",
    )
    .bind(ancestor)
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(receipts, 1, "the edited approval or the move lost the file's resource");

    sqlx::query("update document set flags = flags - 'import' where id = $1")
        .bind(doc)
        .execute(&a.db.pool)
        .await?;
    let mut tx = a.db.pool.begin().await?;
    let again = import_fhir(&mut tx, &a.rt.blobs, doc).await?;
    tx.commit().await?;
    assert_eq!(again.queued, 0, "an unchanged file queued a change: {again:?}");
    assert_eq!(again.reasons.get("duplicate"), Some(&1), "{again:?}");
    let rows = family::list(&mut *a.db.pool.acquire().await?, sam, true).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].notes.as_deref(), Some(notes));
    Ok(())
}

// Shared-relative matching: each row is one situation, with what v1.0.4 would have done for it. A
// resource a shared relative received counts for a link only when it came through that link, by an
// import, an approval or a settled move, and its file is still active on that link's profile.

/// One import's result on one profile: its current relatives, the review items the file holds with
/// the relative each would replace (`new` for none), and the state of the file's move, if any.
async fn matching_outcome(a: &App, target: &str, doc: Uuid, links: &[(&str, Uuid)]) -> anyhow::Result<String> {
    let relatives = family::list(&mut *a.db.pool.acquire().await?, a.family.profile(target), true)
        .await?
        .len();
    let held: Vec<Option<String>> = sqlx::query_scalar(
        "select payload->>'supersedes' from review_item where document_id = $1 and status = 'open' order by id",
    )
    .bind(doc)
    .fetch_all(&a.db.pool)
    .await?;
    let held: Vec<String> = held
        .iter()
        .map(|target| match target {
            None => "new".to_owned(),
            Some(id) => links
                .iter()
                .find(|(_, link)| link.to_string() == *id)
                .map_or_else(|| "other".to_owned(), |(name, _)| (*name).to_owned()),
        })
        .collect();
    let pending: Option<bool> =
        sqlx::query_scalar("select bool_or(pending) from family_ancestor_document_move where document_id = $1")
            .bind(doc)
            .fetch_one(&a.db.pool)
            .await?;
    let moving = match pending {
        Some(true) => " move=pending",
        Some(false) => " move=settled",
        None => "",
    };
    Ok(format!("relatives={relatives} held=[{}]{moving}", held.join(",")))
}

/// A copy of Alex's file `doc` uploaded to `target`. `note` changes the relative and `patient` makes
/// another issuer send it.
async fn family_file_copy(
    a: &App,
    doc: Uuid,
    target: &str,
    id: &str,
    note: Option<&str>,
    patient: Option<&str>,
) -> anyhow::Result<Uuid> {
    let mut tx = a.db.pool.begin().await?;
    let copy = copy_family_bundle(a, &mut tx, doc, a.family.profile(target), |bundle| {
        bundle["id"] = json!(id);
        if let Some(note) = note {
            bundle["entry"][1]["resource"]["note"] = json!([{"text": note}]);
        }
        if let Some(patient) = patient {
            bundle["entry"][0]["resource"]["id"] = json!(patient);
            bundle["entry"][1]["resource"]["patient"]["reference"] = json!(format!("Patient/{patient}"));
        }
    })
    .await?;
    tx.commit().await?;
    Ok(copy)
}

async fn import_family_file(a: &App, doc: Uuid) -> R {
    let mut tx = a.db.pool.begin().await?;
    ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &a.rt.blobs, doc).await?;
    tx.commit().await?;
    Ok(())
}

async fn retract_family_file(a: &App, doc: Uuid) -> R {
    let (status, body) = send(
        a,
        "alex",
        "POST",
        &format!("/documents/{doc}/retract"),
        Some(json!({"reason": "fixture: withdraw this fictional file"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// Upload the same bytes again, which brings a retracted file back, and import it.
async fn reupload_family_file(a: &App, doc: Uuid, target: &str) -> R {
    use ownhealth_core::documents::{NewDocument, create_document};

    let (sha, size): (String, i64) =
        sqlx::query_as("select encode(blob_sha256, 'hex'), size_bytes from document where id = $1")
            .bind(doc)
            .fetch_one(&a.db.pool)
            .await?;
    let mut tx = a.db.pool.begin().await?;
    let again = create_document(
        &mut tx,
        &NewDocument::upload(
            a.family.household_id,
            Some(a.family.profile(target)),
            &sha,
            "application/fhir+json",
            size,
        ),
    )
    .await?
    .id;
    tx.commit().await?;
    assert_eq!(again, doc);
    import_family_file(a, doc).await
}

/// Alex's file (issuer X) created the shared relative on Alex's profile, and a person linked it to
/// Lucía. Returns the app, the file, Alex's link and Lucía's link.
async fn matching_base(lucia_matches_the_file: bool) -> anyhow::Result<(App, Uuid, Uuid, Uuid)> {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (doc, lucia) = fhir_bundle_shared_with_lucia(&a).await?;
    let alex = family::list(&mut *a.db.pool.acquire().await?, a.family.profile("alex"), true)
        .await?
        .pop()
        .expect("Alex's link")
        .id;
    if lucia_matches_the_file {
        match_fhir_patient(&a, a.family.profile("lucia")).await?;
    }
    Ok((a, doc, alex, lucia.id))
}

/// Revisions an approval wrote through `link`.
async fn corrections_through(a: &App, link: Uuid) -> anyhow::Result<i64> {
    count(
        a,
        "select count(*) from family_ancestor_revision where source_member_id = $1",
        link,
    )
    .await
}

/// The profile's current relatives named by `links` (`new` for any other), in list order.
async fn current_links(a: &App, target: &str, links: &[(&str, Uuid)]) -> anyhow::Result<String> {
    let rows = family::list(&mut *a.db.pool.acquire().await?, a.family.profile(target), true).await?;
    let names: Vec<&str> = rows
        .iter()
        .map(|row| {
            links
                .iter()
                .find(|(_, link)| *link == row.id)
                .map_or("new", |(name, _)| *name)
        })
        .collect();
    Ok(format!("links=[{}]", names.join(",")))
}

/// Whether `doc`'s move is pending (`Some(true)`), settled (`Some(false)`) or absent (`None`).
async fn move_pending(a: &App, doc: Uuid) -> anyhow::Result<Option<bool>> {
    Ok(
        sqlx::query_scalar("select bool_or(pending) from family_ancestor_document_move where document_id = $1")
            .bind(doc)
            .fetch_one(&a.db.pool)
            .await?,
    )
}

async fn matching_row(row: &str) -> anyhow::Result<String> {
    const AMENDED: &str = "Fictional register amendment";
    Ok(match row {
        "replay of the same file" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            sqlx::query("update document set flags = flags - 'import' where id = $1")
                .bind(doc)
                .execute(&a.db.pool)
                .await?;
            import_family_file(&a, doc).await?;
            matching_outcome(&a, "alex", doc, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "copy of a correction approved through the link" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let correction = family_file_copy(&a, doc, "alex", "b", Some(AMENDED), None).await?;
            let copy = family_file_copy(&a, doc, "alex", "b2", Some(AMENDED), None).await?;
            import_family_file(&a, correction).await?;
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            import_family_file(&a, copy).await?;
            matching_outcome(&a, "alex", copy, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "new file of the issuer after a settled move onto a link a person added" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let fresh = family_file_copy(&a, doc, "lucia", "fresh", None, None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            import_family_file(&a, fresh).await?;
            matching_outcome(&a, "lucia", fresh, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "moved file retracted, correction approved through the link still active" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let correction = family_file_copy(&a, doc, "lucia", "b", Some(AMENDED), None).await?;
            let copy = family_file_copy(&a, doc, "lucia", "b2", Some(AMENDED), None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            import_family_file(&a, correction).await?;
            let links = [("alex", alex), ("lucia", lucia)];
            assert_eq!(
                matching_outcome(&a, "lucia", correction, &links).await?,
                "relatives=1 held=[lucia]"
            );
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            retract_family_file(&a, doc).await?;
            import_family_file(&a, copy).await?;
            matching_outcome(&a, "lucia", copy, &links).await?
        }
        "another profile's newer receipt, after a settled move" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let newer = family_file_copy(&a, doc, "alex", "a2", Some(AMENDED), None).await?;
            let incoming = family_file_copy(&a, doc, "lucia", "a3", Some(AMENDED), None).await?;
            import_family_file(&a, newer).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            import_family_file(&a, incoming).await?;
            matching_outcome(&a, "lucia", incoming, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "another profile's receipt whose file moved here with no move to settle" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let newer = family_file_copy(&a, doc, "alex", "a2", Some(AMENDED), None).await?;
            import_family_file(&a, newer).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            assign_family_bundle(&a, "alex", newer, "lucia").await?;
            matching_outcome(&a, "lucia", newer, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "another profile's receipt whose move is pending, approved after a settled move" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let newer = family_file_copy(&a, doc, "alex", "a2", Some(AMENDED), None).await?;
            import_family_file(&a, newer).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            assign_family_bundle(&a, "alex", newer, "lucia").await?;
            let links = [("alex", alex), ("lucia", lucia)];
            assert_eq!(
                matching_outcome(&a, "lucia", newer, &links).await?,
                "relatives=1 held=[new] move=pending"
            );
            match_fhir_patient(&a, a.family.profile("lucia")).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            let before = corrections_through(&a, lucia).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            let corrected = corrections_through(&a, lucia).await? - before;
            format!(
                "{} corrections={corrected}",
                matching_outcome(&a, "lucia", newer, &links).await?
            )
        }
        "correction file moved away while its move waits" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let newer = family_file_copy(&a, doc, "alex", "a2", Some(AMENDED), None).await?;
            let incoming = family_file_copy(&a, doc, "alex", "a4", Some(AMENDED), None).await?;
            import_family_file(&a, newer).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            assign_family_bundle(&a, "alex", newer, "lucia").await?;
            import_family_file(&a, incoming).await?;
            matching_outcome(&a, "alex", incoming, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "file moved on from the link a settled move reused" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let_alex_import_for_sam(&a).await?;
            match_fhir_patient(&a, a.family.profile("sam")).await?;
            let at_lucia = family_file_copy(&a, doc, "lucia", "fresh-lucia", None, None).await?;
            let at_sam = family_file_copy(&a, doc, "sam", "fresh-sam", None, None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            assign_family_bundle(&a, "alex", doc, "sam").await?;
            let links = [("alex", alex), ("lucia", lucia)];
            import_family_file(&a, at_lucia).await?;
            import_family_file(&a, at_sam).await?;
            format!(
                "lucia: {}; sam: {}",
                matching_outcome(&a, "lucia", at_lucia, &links).await?,
                matching_outcome(&a, "sam", at_sam, &links).await?
            )
        }
        "link a person added, no move" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let fresh = family_file_copy(&a, doc, "lucia", "fresh", None, None).await?;
            import_family_file(&a, fresh).await?;
            matching_outcome(&a, "lucia", fresh, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "discarded move" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let fresh = family_file_copy(&a, doc, "lucia", "fresh", None, None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            let item = moved_family_review(&a, doc).await?;
            let (status, body) = send(
                &a,
                "alex",
                "POST",
                &format!("/review/{item}/reject"),
                Some(json!({"reason": "fixture: not this register"})),
            )
            .await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            match_fhir_patient(&a, a.family.profile("lucia")).await?;
            import_family_file(&a, fresh).await?;
            matching_outcome(&a, "lucia", fresh, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "pending move" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let fresh = family_file_copy(&a, doc, "lucia", "fresh", None, None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            match_fhir_patient(&a, a.family.profile("lucia")).await?;
            assert_eq!(
                move_pending(&a, doc).await?,
                Some(true),
                "the move settled before the import"
            );
            import_family_file(&a, fresh).await?;
            assert_eq!(
                move_pending(&a, doc).await?,
                Some(true),
                "another file's import settled the move"
            );
            matching_outcome(&a, "lucia", fresh, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "two issuers share one link" => {
            ownhealth_ingest_structured::register();
            let a = app().await?;
            let (doc, _, _, _, _) = imported_ancestor_with_evidence(&a).await?;
            let lucia = a.family.profile("lucia");
            match_fhir_patient(&a, lucia).await?;
            const Y: Option<&str> = Some("alex-at-another-issuer");
            let other = family_file_copy(&a, doc, "lucia", "y", None, Y).await?;
            let same = family_file_copy(&a, doc, "lucia", "x-copy", None, None).await?;
            let changed = family_file_copy(&a, doc, "lucia", "x-changed", Some(AMENDED), None).await?;
            let other_changed = family_file_copy(&a, doc, "lucia", "y-changed", Some(AMENDED), Y).await?;
            // Lucía's link to the relative carries the other issuer's source.
            import_family_file(&a, other).await?;
            let mut conn = a.db.pool.acquire().await?;
            let independent = family::list(&mut conn, lucia, true).await?.pop().expect("Y's relative");
            family::retract(&mut conn, independent.id, "fixture: link the original relative").await?;
            let original = family::list(&mut conn, a.family.profile("alex"), true)
                .await?
                .pop()
                .expect("Alex's link");
            family::ancestors::link_descendant(
                &mut conn,
                &original,
                lucia,
                "GGRFTH",
                false,
                a.family.user("alex"),
                &SrcRef::Id(independent.src_id),
            )
            .await?;
            let link = family::list(&mut conn, lucia, true)
                .await?
                .pop()
                .expect("Lucía's link")
                .id;
            drop(conn);
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            let links = [("lucia", link)];
            let mut out = Vec::new();
            for (name, file) in [("x-copy", same), ("x-changed", changed), ("y-changed", other_changed)] {
                import_family_file(&a, file).await?;
                out.push(format!(
                    "{name}: {}",
                    matching_outcome(&a, "lucia", file, &links).await?
                ));
            }
            out.join("; ")
        }
        "retracted correction file uploaded again" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let correction = family_file_copy(&a, doc, "lucia", "b", Some(AMENDED), None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            import_family_file(&a, correction).await?;
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            retract_family_file(&a, correction).await?;
            reupload_family_file(&a, correction, "lucia").await?;
            matching_outcome(&a, "lucia", correction, &[("alex", alex), ("lucia", lucia)]).await?
        }
        "retracted file that created the link uploaded again" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            retract_family_file(&a, doc).await?;
            reupload_family_file(&a, doc, "alex").await?;
            matching_outcome(&a, "alex", doc, &[("alex", alex), ("lucia", lucia)]).await?
        }
        other => anyhow::bail!("unknown row {other}"),
    })
}

/// The rows about which files a shared relative's link belongs to, in their own test so each test's
/// future stays small enough for a test thread's stack.
async fn receipt_owner_row(row: &str) -> anyhow::Result<String> {
    const AMENDED: &str = "Fictional register amendment";
    Ok(match row {
        "file that created the link retracted, its correction through that link still active" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let correction = family_file_copy(&a, doc, "alex", "b", Some(AMENDED), None).await?;
            let copy = family_file_copy(&a, doc, "alex", "b2", Some(AMENDED), None).await?;
            import_family_file(&a, correction).await?;
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            retract_family_file(&a, doc).await?;
            import_family_file(&a, copy).await?;
            let links = [("alex", alex), ("lucia", lucia)];
            format!(
                "{} {}",
                matching_outcome(&a, "alex", copy, &links).await?,
                current_links(&a, "alex", &links).await?
            )
        }
        "file that created the link moved away, its correction through that link still active" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let correction = family_file_copy(&a, doc, "alex", "b", Some(AMENDED), None).await?;
            let copy = family_file_copy(&a, doc, "alex", "b2", Some(AMENDED), None).await?;
            import_family_file(&a, correction).await?;
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            import_family_file(&a, copy).await?;
            let links = [("alex", alex), ("lucia", lucia)];
            format!(
                "{} {}",
                matching_outcome(&a, "alex", copy, &links).await?,
                current_links(&a, "alex", &links).await?
            )
        }
        "file that created the link retracted, then its correction" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let correction = family_file_copy(&a, doc, "alex", "b", Some(AMENDED), None).await?;
            import_family_file(&a, correction).await?;
            accept_moved_family_item(&a, "alex", correction, json!({})).await?;
            retract_family_file(&a, doc).await?;
            retract_family_file(&a, correction).await?;
            let links = [("alex", alex), ("lucia", lucia)];
            format!(
                "{} {}",
                matching_outcome(&a, "alex", correction, &links).await?,
                current_links(&a, "alex", &links).await?
            )
        }
        "a person's correction while a received file's move waits, then the move approved" => {
            let (a, doc, alex, lucia) = matching_base(false).await?;
            let newer = family_file_copy(&a, doc, "alex", "a2", Some(AMENDED), None).await?;
            import_family_file(&a, newer).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            assign_family_bundle(&a, "alex", newer, "lucia").await?;
            match_fhir_patient(&a, a.family.profile("lucia")).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            const MANUAL: &str = "Fictional note a person added";
            let mut conn = a.db.pool.acquire().await?;
            let row = family::get(&mut conn, lucia).await?.expect("Lucía's link");
            let mut corrected = MemberIn::new(a.family.profile("lucia"), &row.relationship);
            corrected.deceased = true;
            corrected.notes = Some(MANUAL.into());
            family::ancestors::correct(&mut conn, &row, &corrected, a.family.user("alex")).await?;
            drop(conn);
            let before = corrections_through(&a, lucia).await?;
            accept_moved_family_item(&a, "alex", newer, json!({})).await?;
            let corrected = corrections_through(&a, lucia).await? - before;
            let notes = family::get(&mut *a.db.pool.acquire().await?, lucia)
                .await?
                .expect("Lucía's link")
                .notes;
            let notes = if notes.as_deref() == Some(MANUAL) {
                "kept"
            } else {
                "replaced"
            };
            format!(
                "{} corrections={corrected} notes={notes}",
                matching_outcome(&a, "lucia", newer, &[("alex", alex), ("lucia", lucia)]).await?
            )
        }
        "former profile deleted after a settled move" => {
            let (a, doc, alex, lucia) = matching_base(true).await?;
            let fresh = family_file_copy(&a, doc, "lucia", "fresh", None, None).await?;
            assign_family_bundle(&a, "alex", doc, "lucia").await?;
            assert_eq!(move_pending(&a, doc).await?, Some(false), "the move did not settle");
            let mut tx = a.db.pool.begin().await?;
            ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("alex")).await?;
            tx.commit().await?;
            import_family_file(&a, fresh).await?;
            let links = [("alex", alex), ("lucia", lucia)];
            format!(
                "{} {}",
                matching_outcome(&a, "lucia", fresh, &links).await?,
                current_links(&a, "lucia", &links).await?
            )
        }
        other => anyhow::bail!("unknown row {other}"),
    })
}

/// A shared relative's link is compared with the resource another file sent it. A reviewer who
/// cannot open that file never resolves an approval against it: Sam, who may read Lucía's records
/// but not sensitive ones, approves a held file while the only resource Lucía's link received is in
/// a sensitive file. The approval treats the relative as new, as it does for any version the
/// reviewer cannot read.
#[tokio::test]
async fn an_approval_never_compares_with_a_resource_from_a_file_the_reviewer_cannot_open() -> R {
    const AMENDED: &str = "Fictional register amendment";
    let (a, doc, _, lucia) = matching_base(false).await?;
    let held = family_file_copy(&a, doc, "lucia", "b", Some(AMENDED), None).await?;
    // An assistant supplied this file: its relative waits for a person, who resolves it then.
    sqlx::query("update document set flags = flags || '{\"reviewed_ingest\": true}'::jsonb where id = $1")
        .bind(held)
        .execute(&a.db.pool)
        .await?;
    import_family_file(&a, held).await?;
    assign_family_bundle(&a, "alex", doc, "lucia").await?;
    accept_moved_family_item(&a, "alex", doc, json!({})).await?;
    assert_eq!(move_pending(&a, doc).await?, Some(false), "the move did not settle");
    let received: i64 = count(
        &a,
        "select count(*) from family_ancestor_revision where received_member_id = $1",
        lucia,
    )
    .await?;
    assert_eq!(received, 1, "Lucía's link did not receive the moved file's resource");
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1}'::jsonb where id = $1")
        .bind(doc)
        .execute(&a.db.pool)
        .await?;
    let target = a.family.profile("lucia");
    let sam_user = a.family.user("sam");
    let mut tx = a.db.pool.begin().await?;
    set_grant(
        &mut tx,
        sam_user,
        target,
        "caregiver",
        Some(&scope_set(["read:summary", "read:records"])),
        Some(a.family.user("alex")),
        None,
    )
    .await?;
    tx.commit().await?;
    let item = moved_family_review(&a, held).await?;
    let mut tx = a.db.pool.begin().await?;
    let accepted = ownhealth_core::review::accept(&mut tx, item, sam_user, None).await;
    assert!(accepted.is_ok(), "{:?}", accepted.err());
    tx.commit().await?;
    let rows = family::list(&mut *a.db.pool.acquire().await?, target, true).await?;
    assert_eq!(rows.len(), 2, "the approval resolved against a file Sam cannot open");
    Ok(())
}

/// Every shared-relative situation with the outcome v1.0.4 gives it. A replay or a copy of what a
/// link already received is a duplicate; a change targets the link that received the issuer's
/// resource; a link that never received it matches nothing. The SMART Health Card replay after an
/// approved correction is `replaying_a_card_after_its_files_correction_was_approved_adds_no_second_relative`,
/// and a card file whose later card came from another issuer is
/// `a_later_card_matches_the_relative_an_earlier_card_of_a_card_file_shared` (both in `shc.rs`).
#[tokio::test]
async fn shared_relative_matching_follows_v1_0_4_in_every_situation() -> R {
    let rows = [
        ("replay of the same file", "relatives=1 held=[]"),
        ("copy of a correction approved through the link", "relatives=1 held=[]"),
        (
            "new file of the issuer after a settled move onto a link a person added",
            "relatives=1 held=[]",
        ),
        (
            "moved file retracted, correction approved through the link still active",
            "relatives=1 held=[]",
        ),
        (
            "another profile's newer receipt, after a settled move",
            "relatives=1 held=[lucia]",
        ),
        (
            "another profile's receipt whose file moved here with no move to settle",
            "relatives=1 held=[] move=settled",
        ),
        (
            "another profile's receipt whose move is pending, approved after a settled move",
            "relatives=1 held=[] move=settled corrections=0",
        ),
        (
            "correction file moved away while its move waits",
            "relatives=1 held=[alex]",
        ),
        (
            "file moved on from the link a settled move reused",
            "lucia: relatives=2 held=[]; sam: relatives=1 held=[]",
        ),
        ("link a person added, no move", "relatives=2 held=[]"),
        ("discarded move", "relatives=2 held=[]"),
        ("pending move", "relatives=1 held=[]"),
        (
            "two issuers share one link",
            "x-copy: relatives=1 held=[]; x-changed: relatives=1 held=[lucia]; y-changed: relatives=1 held=[lucia]",
        ),
        ("retracted correction file uploaded again", "relatives=1 held=[]"),
        (
            "retracted file that created the link uploaded again",
            "relatives=1 held=[]",
        ),
    ];
    let mut failed = Vec::new();
    for (row, expected) in rows {
        let got = matching_row(row).await?;
        let verdict = if got == expected { "ok  " } else { "FAIL" };
        println!("{verdict} {row}: expected {expected}, got {got}");
        if got != expected {
            failed.push(row);
        }
    }
    assert!(failed.is_empty(), "rows that differ from v1.0.4: {failed:?}");
    Ok(())
}

/// A shared relative's link belongs to every file whose resource reached it. It stays while one of
/// them is still active on its profile, as v1.0.4 kept the version a later file had corrected, and
/// goes with the last. A moved file's own resource that the relative already holds settles its move
/// without rewriting the shared facts, and deleting the profile the file left keeps the match.
#[tokio::test]
async fn a_shared_relatives_link_belongs_to_every_file_that_reached_it() -> R {
    let rows = [
        (
            "file that created the link retracted, its correction through that link still active",
            "relatives=1 held=[] links=[alex]",
        ),
        (
            "file that created the link moved away, its correction through that link still active",
            "relatives=1 held=[] links=[alex]",
        ),
        (
            "file that created the link retracted, then its correction",
            "relatives=0 held=[] links=[]",
        ),
        (
            "a person's correction while a received file's move waits, then the move approved",
            "relatives=1 held=[] move=settled corrections=0 notes=kept",
        ),
        (
            "former profile deleted after a settled move",
            "relatives=1 held=[] links=[lucia]",
        ),
    ];
    let mut failed = Vec::new();
    for (row, expected) in rows {
        let got = receipt_owner_row(row).await?;
        let verdict = if got == expected { "ok  " } else { "FAIL" };
        println!("{verdict} {row}: expected {expected}, got {got}");
        if got != expected {
            failed.push(row);
        }
    }
    assert!(failed.is_empty(), "rows that differ from v1.0.4: {failed:?}");
    Ok(())
}
