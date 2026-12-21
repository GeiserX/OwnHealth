//! v0.3 Insight family history: the relatives' table, its link to a relative's own profile, the REST
//! routes and the pedigree, each test on its own throwaway database as a browser session.

use anyhow::Context as _;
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
    // a heart attack at 99 for a living uncle born 68 years ago, or at 70 for one who died at 64
    use chrono::Datelike;
    let born = chrono::Utc::now().year() - 68;
    for body in [
        json!({"relationship": "PUNCLE", "born_year": born, "conditions": [{"kind": "mi", "onset_age": 99}]}),
        json!({"relationship": "PUNCLE", "death_age": 64, "conditions": [{"kind": "mi", "onset_age": 70}]}),
    ] {
        let (s, e) = send(&a, "alex", "POST", "/profiles/alex/family", Some(body)).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        assert!(
            e["detail"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("is above the relative's age")),
            "{e}"
        );
    }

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

/// Promoting a local relative keeps its private profile document on the profile's new link (#240).
/// Only that profile sees the document or its name; another linked profile sees the shared evidence
/// only. The owner can still detach the document from the shared link afterwards.
#[tokio::test]
async fn promotion_keeps_a_private_document_on_the_originating_link_only() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let bytes = b"Synthetic burial register extract";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?;
    let mut c = a.db.pool.acquire().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("synthetic-register-extract.pdf"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "application/pdf",
                bytes.len() as i64,
            )
        },
    )
    .await?
    .id;
    drop(c);
    let uri = "/profiles/alex/family";
    let body = json!({"relationship": "GGRFTH", "display_name": "Synthetic Fenwick", "deceased": true});
    let mut add = body.clone();
    add["attach_document_ids"] = json!([doc]);
    let (status, local) = send(&a, "alex", "POST", uri, Some(add)).await?;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    assert_eq!(local["documents"][0]["id"], json!(doc));

    let mut promotion = body.clone();
    promotion["shared"] = json!(true);
    let local_id = local["id"].as_str().expect("local relative");
    let (status, shared) = send(&a, "alex", "PUT", &format!("{uri}/{local_id}"), Some(promotion)).await?;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["shared"], true);
    assert_eq!(
        shared["documents"],
        json!([]),
        "a private document is not shared evidence"
    );
    assert_eq!(shared["profile_documents"][0]["id"], json!(doc));
    assert_eq!(
        shared["profile_documents"][0]["filename"],
        "synthetic-register-extract.pdf"
    );
    let (_, listed) = send(&a, "alex", "GET", uri, None).await?;
    let row = listed["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|row| row["id"] == shared["id"])
        .expect("Alex's shared link")
        .clone();
    assert_eq!(row["profile_documents"][0]["id"], json!(doc));

    // Evidence attached to the ancestor itself is what Sam's link shows.
    let evidence = Uuid::new_v4();
    let evidence_sha =
        a.rt.blobs
            .put_bytes(BlobOwner::Pending(evidence), b"Synthetic parish page")?;
    sqlx::query(
        "insert into family_ancestor_document (id, staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         values ($1, $2, $3, decode($4, 'hex'), 'application/octet-stream', 21)",
    )
    .bind(evidence)
    .bind(alex)
    .bind(a.family.user("alex"))
    .bind(&evidence_sha)
    .execute(&a.db.pool)
    .await?;
    let shared_id = shared["id"].as_str().expect("shared link");
    let mut attach = body.clone();
    attach["shared_revision"] = shared["shared_revision"].clone();
    attach["attach_document_ids"] = json!([evidence]);
    let (status, with_evidence) = send(&a, "alex", "PUT", &format!("{uri}/{shared_id}"), Some(attach)).await?;
    assert_eq!(status, StatusCode::OK, "{with_evidence}");
    assert_eq!(with_evidence["documents"][0]["id"], json!(evidence));
    assert_eq!(with_evidence["profile_documents"][0]["id"], json!(doc));
    let (status, response) = send(
        &a,
        "alex",
        "POST",
        &format!("{uri}/{shared_id}/descendants"),
        Some(json!({"profile":"sam", "relationship":"GGRFTH"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    let (_, sam) = send(&a, "sam", "GET", "/profiles/sam/family", None).await?;
    let sam_row = sam["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|row| row["shared"] == true)
        .expect("Sam's shared link")
        .clone();
    assert_eq!(sam_row["documents"][0]["id"], json!(evidence));
    assert_eq!(sam_row["profile_documents"], json!([]));
    assert!(!sam.to_string().contains(&doc.to_string()), "{sam}");
    assert!(!sam.to_string().contains("synthetic-register-extract"), "{sam}");

    // The owner detaches the private document through the shared link; the evidence stays.
    let mut detach = body;
    detach["shared_revision"] = with_evidence["shared_revision"].clone();
    detach["detach_document_ids"] = json!([doc]);
    let (status, detached) = send(&a, "alex", "PUT", &format!("{uri}/{shared_id}"), Some(detach)).await?;
    assert_eq!(status, StatusCode::OK, "{detached}");
    assert_eq!(detached["profile_documents"], json!([]));
    assert_eq!(detached["documents"][0]["id"], json!(evidence));
    Ok(())
}

/// A relative imported from a file stays on its profile: the REST edit that would share it is refused
/// with the reason, and the relative stays as it was.
#[tokio::test]
async fn an_imported_relative_cannot_be_shared() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        import_ref: Some("synthetic-register/FamilyMemberHistory/grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(
        &mut *a.db.pool.acquire().await?,
        &relative,
        &imported,
        "import",
        None,
        None,
    )
    .await?;
    let path = format!("/profiles/alex/family/{}", row.id);
    let promotion = json!({"relationship": "GGRFTH", "deceased": true, "shared": true});
    let (status, refused) = send(&a, "alex", "PUT", &path, Some(promotion)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused
            .to_string()
            .contains(family::ancestors::PROMOTION_IMPORTED_MESSAGE),
        "{refused}"
    );
    let current = family::get(&mut *a.db.pool.acquire().await?, row.id)
        .await?
        .expect("the relative");
    assert_eq!((current.status.as_str(), current.ancestor_id), ("current", None));
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor where household_id = $1",
            a.family.household_id
        )
        .await?,
        0
    );
    Ok(())
}

/// A local correction does not make an imported relative shareable: the corrected version has a
/// person's source, but the relative still came from the file, so sharing it is refused.
#[tokio::test]
async fn an_imported_relative_stays_unshareable_after_a_local_correction() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        import_ref: Some("synthetic-register/FamilyMemberHistory/corrected-grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(
        &mut *a.db.pool.acquire().await?,
        &relative,
        &imported,
        "import",
        None,
        None,
    )
    .await?;
    let correction = json!({"relationship": "GGRFTH", "deceased": true, "notes": "Checked against the register."});
    let (status, corrected) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{}", row.id),
        Some(correction),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{corrected}");
    let successor: Uuid = corrected["id"].as_str().expect("the corrected version").parse()?;
    assert_ne!(successor, row.id);
    let promotion = json!({"relationship": "GGRFTH", "deceased": true, "shared": true});
    let (status, refused) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{successor}"),
        Some(promotion),
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused
            .to_string()
            .contains(family::ancestors::PROMOTION_IMPORTED_MESSAGE),
        "{refused}"
    );
    let current = family::get(&mut *a.db.pool.acquire().await?, successor)
        .await?
        .expect("the corrected relative");
    assert_eq!((current.status.as_str(), current.ancestor_id), ("current", None));
    assert_eq!(
        count(
            &a,
            "select count(*) from family_ancestor where household_id = $1",
            a.family.household_id
        )
        .await?,
        0
    );
    Ok(())
}

/// A correction of a relative read from a file keeps the deceased flag the file stated: a living
/// father whose heart attack contributed to death (as only a file records it) stays living after a
/// notes-only correction. Setting `deceased` still marks him deceased.
#[tokio::test]
async fn a_correction_of_an_imported_living_relative_keeps_him_living() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut relative = MemberIn::new(alex, "FTH");
    relative.conditions = vec![FamilyCondition {
        kind: "mi".into(),
        contributed_to_death: Some(true),
        ..FamilyCondition::default()
    }];
    relative.from_file = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        import_ref: Some("synthetic-register/FamilyMemberHistory/living-father".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(
        &mut *a.db.pool.acquire().await?,
        &relative,
        &imported,
        "import",
        None,
        None,
    )
    .await?;
    let imported_row = family::get(&mut *a.db.pool.acquire().await?, row.id)
        .await?
        .expect("the imported relative");
    assert!(!imported_row.deceased);
    let correct = async |id: Uuid, body: Value| -> anyhow::Result<family::Member> {
        let (status, corrected) = send(&a, "alex", "PUT", &format!("/profiles/alex/family/{id}"), Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{corrected}");
        let id: Uuid = corrected["id"].as_str().expect("the corrected version").parse()?;
        Ok(family::get(&mut *a.db.pool.acquire().await?, id)
            .await?
            .expect("the corrected relative"))
    };
    let conditions = json!([{"kind": "mi", "contributed_to_death": true}]);
    let notes_only = correct(
        row.id,
        json!({"relationship": "FTH", "conditions": conditions, "notes": "Checked against the register."}),
    )
    .await?;
    assert!(
        !notes_only.deceased,
        "a notes-only correction keeps the file's living relative living"
    );
    let marked = correct(
        notes_only.id,
        json!({"relationship": "FTH", "conditions": conditions, "deceased": true}),
    )
    .await?;
    assert!(marked.deceased);
    Ok(())
}

#[tokio::test]
async fn a_correction_keeps_an_imported_death_age_the_years_since_birth_rule_out() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    // as 1.0.4 stored it from a file: born 2000, died at 80, no death date
    let mut relative = MemberIn::new(alex, "FTH");
    (relative.born_year, relative.deceased, relative.death_age) = (Some(2000), true, Some(80));
    relative.queued_before_dates = true;
    relative.from_file = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        import_ref: Some("synthetic-register/FamilyMemberHistory/young-father".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(
        &mut *a.db.pool.acquire().await?,
        &relative,
        &imported,
        "import",
        None,
        None,
    )
    .await?;
    // every recorded field sent again, with new notes
    let recorded = json!({
        "relationship": "FTH", "born_year": 2000, "deceased": true, "death_age": 80,
        "notes": "Checked against the register.",
    });
    let (status, out) = send(
        &a,
        "alex",
        "PUT",
        &format!("/profiles/alex/family/{}", row.id),
        Some(recorded),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{out}");
    let id: Uuid = out["id"].as_str().expect("the corrected version").parse()?;
    let stored = family::get(&mut *a.db.pool.acquire().await?, id)
        .await?
        .expect("the corrected relative");
    assert_eq!(
        (
            stored.born_year,
            stored.death_age,
            stored.deceased,
            stored.notes.as_deref()
        ),
        (Some(2000), Some(80), true, Some("Checked against the register."))
    );
    // a correction that changes a date field is checked in full
    for changed in [
        json!({"relationship": "FTH", "born_year": 2001, "deceased": true, "death_age": 80}),
        json!({"relationship": "FTH", "born_year": 2000, "deceased": true, "death_age": 81}),
    ] {
        let (status, out) = send(&a, "alex", "PUT", &format!("/profiles/alex/family/{id}"), Some(changed)).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    }
    Ok(())
}

#[tokio::test]
async fn unlinking_a_hidden_relative_answers_the_same_whatever_its_hidden_conditions() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    // Sam writes on Alex and cannot read Carmen, so a relative linked to Carmen is masked
    let cats = scope_set(["read:summary", "read:records", "read:sensitive"]);
    set_grant(
        &mut *a.db.pool.acquire().await?,
        a.family.user("sam"),
        alex,
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    let mut answers = Vec::new();
    for hidden_contribution in [true, false] {
        let mut mother = MemberIn::new(alex, "MTH");
        mother.born_year = Some(1955);
        mother.conditions = vec![FamilyCondition {
            kind: if hidden_contribution { "mi" } else { "t2d" }.into(),
            contributed_to_death: hidden_contribution.then_some(true),
            ..FamilyCondition::default()
        }];
        mother.from_file = true;
        let imported = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            import_ref: Some(format!(
                "synthetic-register/FamilyMemberHistory/mother-{hidden_contribution}"
            )),
            ..SrcIn::new("fhir_import")
        });
        let row = family::add(
            &mut *a.db.pool.acquire().await?,
            &mother,
            &imported,
            "import",
            None,
            Some(a.family.profile("carmen")),
        )
        .await?;
        let (status, out) = send(
            &a,
            "sam",
            "PUT",
            &format!("/profiles/alex/family/{}", row.id),
            Some(json!({
                "relationship": "MTH", "linked_profile": null,
                "conditions": [{"kind": "mi", "contributed_to_death": true}],
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{out}");
        answers.push((out["deceased"].clone(), out["conditions"].clone()));
    }
    assert_eq!(
        answers[0], answers[1],
        "the answer must not depend on conditions the writer cannot read"
    );
    assert_eq!(answers[0].0, json!(true));
    Ok(())
}

#[tokio::test]
async fn a_promoted_attachment_moved_to_another_profile_leaves_the_shared_link() -> R {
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
    let (status, shared) = send(&a, "alex", "PUT", &update, Some(promotion)).await?;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["shared"], true, "{shared}");
    assert_eq!(shared["documents"], json!([]));
    assert_eq!(shared["profile_documents"][0]["id"], json!(doc));
    let link: Uuid = serde_json::from_value(shared["id"].clone())?;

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
    .bind(link)
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    assert_eq!(owner, a.family.profile("sam"));

    // A document moved to another profile no longer shows on Alex's link.
    let (_, listed) = send(&a, "alex", "GET", uri, None).await?;
    let row = listed["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|row| row["id"] == shared["id"])
        .expect("Alex's shared link")
        .clone();
    assert_eq!(row["profile_documents"], json!([]), "{row}");
    Ok(())
}

/// A document moved to another profile stays behind when its relative gets a new version, through a
/// local correction or a promotion: the new versions carry only documents still on this profile.
#[tokio::test]
async fn a_document_moved_before_a_new_version_is_not_carried_to_it() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let_alex_import_for_sam(&a).await?;
    let bytes = b"Synthetic moved register fixture";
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
    let mut relatives = Vec::new();
    for relationship in ["GGRFTH", "GGRMTH"] {
        let (status, member) = send(
            &a,
            "alex",
            "POST",
            uri,
            Some(json!({"relationship": relationship, "deceased": true, "attach_document_ids": [doc]})),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{member}");
        relatives.push(member["id"].as_str().expect("relative").to_string());
    }
    let (status, moved) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{doc}/assign"),
        Some(json!({"profile": "sam"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{moved}");

    let (status, corrected) = send(
        &a,
        "alex",
        "PUT",
        &format!("{uri}/{}", relatives[0]),
        Some(json!({"relationship": "GGRFTH", "deceased": true, "notes": "Synthetic correction"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{corrected}");
    let (status, shared) = send(
        &a,
        "alex",
        "PUT",
        &format!("{uri}/{}", relatives[1]),
        Some(json!({"relationship": "GGRMTH", "deceased": true, "shared": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["shared"], true, "{shared}");
    for (what, version) in [("correction", &corrected), ("promotion", &shared)] {
        let id: Uuid = serde_json::from_value(version["id"].clone())?;
        let carried: i64 = sqlx::query_scalar(
            "select count(*) from family_member_document where family_member_id = $1 and document_id = $2",
        )
        .bind(id)
        .bind(doc)
        .fetch_one(&a.db.pool)
        .await?;
        assert_eq!(carried, 0, "the {what} carried a document now on another profile");
    }
    Ok(())
}

/// A caregiver who cannot open a document attached to a shared link gets the same refusal when
/// detaching it as for a document that is not attached or does not exist, so the answer does not
/// tell whether the hidden document is there. The document stays attached.
#[tokio::test]
async fn detaching_a_hidden_profile_document_answers_like_an_unknown_one() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let a = app().await?;
    let alex = a.family.profile("alex");
    set_grant(
        &mut *a.db.pool.acquire().await?,
        a.family.user("sam"),
        alex,
        "caregiver",
        Some(&scope_set(["read:summary", "read:records"])),
        None,
        None,
    )
    .await?;
    let mut docs = Vec::new();
    for bytes in [&b"Synthetic attached letter"[..], &b"Synthetic unattached letter"[..]] {
        let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
        docs.push(
            create_document(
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
            .id,
        );
    }
    let (attached, unattached) = (docs[0], docs[1]);
    let uri = "/profiles/alex/family";
    let (status, local) = send(
        &a,
        "sam",
        "POST",
        uri,
        Some(json!({"relationship": "GGRFTH", "deceased": true, "attach_document_ids": [attached]})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    let local_id = local["id"].as_str().expect("local relative");
    let (status, shared) = send(
        &a,
        "sam",
        "PUT",
        &format!("{uri}/{local_id}"),
        Some(json!({"relationship": "GGRFTH", "deceased": true, "shared": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["profile_documents"][0]["id"], json!(attached), "{shared}");
    sqlx::query("update document set flags = flags || jsonb_build_object('sensitive', true) where id = any($1)")
        .bind(&docs)
        .execute(&a.db.pool)
        .await?;

    let link = shared["id"].as_str().expect("shared link");
    let mut answers = Vec::new();
    for id in [attached, unattached, Uuid::new_v4()] {
        let detach = json!({
            "relationship": "GGRFTH", "deceased": true,
            "shared_revision": shared["shared_revision"], "detach_document_ids": [id],
        });
        answers.push(send(&a, "sam", "PUT", &format!("{uri}/{link}"), Some(detach)).await?);
    }
    assert_eq!(answers[0].0, StatusCode::NOT_FOUND, "{}", answers[0].1);
    assert_eq!(
        answers[0], answers[2],
        "a hidden attached document answers like a random id"
    );
    assert_eq!(
        answers[1], answers[2],
        "a hidden unattached document answers like a random id"
    );
    let link: Uuid = link.parse()?;
    let kept = family::attached_documents(&mut *a.db.pool.acquire().await?, link, &[attached]).await?;
    assert_eq!(kept, vec![attached], "the refused detach leaves the document attached");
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
    assert!(
        record["meta"]["tag"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag["system"] == family::ancestors::FHIR_TAG)),
        "{record}"
    );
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

/// A shared relative a person added on Alex's profile, with an evidence file, Alex as editor and a
/// parent edge: (ancestor, edge, evidence, sha).
async fn manual_ancestor_with_evidence(a: &App) -> anyhow::Result<(Uuid, Uuid, Uuid, String)> {
    use ownhealth_core::blobs::BlobOwner;

    let alex = a.family.profile("alex");
    let user = a.family.user("alex");
    let mut tx = a.db.pool.begin().await?;
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    relative.death_date = Some("1948".into());
    let source = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    });
    let created = family::ancestors::create(&mut tx, &relative, &source, "person", Some(user)).await?;
    let row = family::get(&mut tx, created.id).await?.expect("shared relative");
    let ancestor = row.ancestor_id.expect("shared ancestor");
    let evidence = Uuid::new_v4();
    let bytes = b"Fictional registry page for the shared relative";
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
    sqlx::query("insert into family_ancestor_editor (ancestor_id, user_id) values ($1, $2) on conflict do nothing")
        .bind(ancestor)
        .bind(user)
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
    Ok((ancestor, edge, evidence, sha))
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

/// Retracting a file touches only the profile's own relatives, as in v1.0.4. Shared links whose
/// source is the file (only a build that shared imports could write one) stay current, and the
/// retraction finishes while another transaction holds their shared relatives.
#[tokio::test]
async fn document_retraction_never_waits_on_or_withdraws_a_shared_relative() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::ensure_src;

    let mut setup = a.db.pool.begin().await?;
    // the upload locks the profile and the relatives below write history: the head comes first
    ownhealth_core::family::shared::lock_history(&mut setup, a.family.household_id).await?;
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
            "insert into family_member (id, profile_id, ancestor_id, relationship, deceased, src_id, fhir, link_kind)
             values ($1, $2, $3, 'GGRFTH', true, $4, '{}', 'file')",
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
    sqlx::query("select id from family_ancestor where id = any($1) for no key update")
        .bind(vec![smaller, larger])
        .execute(&mut *old)
        .await?;
    let old_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *old)
        .await?;
    let pool = a.db.pool.clone();
    let retraction = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, doc, "synthetic withdrawal")
            .await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    });
    let finished = answers_without_waiting_behind(&a.db.pool, old_pid, retraction).await;
    old.rollback().await?;
    finished.context("the retraction waited on a shared relative")???;
    let current: i64 =
        sqlx::query_scalar("select count(*) from family_member where id = any($1) and status = 'current'")
            .bind(vec![smaller, larger])
            .fetch_one(&a.db.pool)
            .await?;
    assert_eq!(current, 2, "the retraction withdrew a shared link");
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
    // an unlinked endpoint reads as unknown through every family read (#305 review round 2,
    // finding 8), so its row is checked directly
    let status: String = sqlx::query_scalar("select status from family_member where id = $1")
        .bind(member.parse::<Uuid>()?)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(status, "retracted");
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

/// Tomás from Alex's file and from Sam's, Sam listed as his editor and one evidence file on him:
/// (Alex's link, Sam's file, Tomás, the evidence).
async fn tomas_on_alex_and_sam(a: &App) -> anyhow::Result<(Uuid, Uuid, Uuid, Uuid)> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::family::intake;
    use ownhealth_core::review;
    let (alex, sam, user) = (a.family.profile("alex"), a.family.profile("sam"), a.family.user("alex"));
    let_alex_import_for_sam(a).await?;
    let tomas = |server: &str| {
        json!({"fullUrl": format!("https://fhir.{server}.example/r4/FamilyMemberHistory/tomas"), "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}})
    };
    upload_relatives(a, alex, vec![tomas("one")]).await?;
    let file = upload_relatives(a, sam, vec![tomas("two")]).await?;
    let mut c = a.db.pool.acquire().await?;
    let id: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'family_link' and status = 'open'",
    )
    .bind(file)
    .fetch_one(&mut *c)
    .await?;
    let item = review::get_item(&mut c, id).await?.expect("link item");
    let digest = intake::preview(&mut c, &item, user, None).await?["digest"].clone();
    let mut tx = sqlx::Connection::begin(&mut *c).await?;
    review::accept(&mut tx, id, user, Some(&json!({"digest_seen": digest}))).await?;
    tx.commit().await?;
    let ancestor: Uuid = sqlx::query_scalar("select ancestor_id from family_link_visible where profile_id = $1")
        .bind(sam)
        .fetch_one(&mut *c)
        .await?;
    let link: Uuid =
        sqlx::query_scalar("select member_id from family_link_visible where profile_id = $1 and ancestor_id = $2")
            .bind(alex)
            .bind(ancestor)
            .fetch_one(&mut *c)
            .await?;
    let evidence = Uuid::new_v4();
    let bytes = b"Fictional parish register page for Tomas";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Pending(evidence), bytes)?;
    sqlx::query(
        "insert into family_ancestor_document (id, ancestor_id, blob_sha256, mime, size_bytes)
         values ($1, $2, decode($3, 'hex'), 'application/octet-stream', $4)",
    )
    .bind(evidence)
    .bind(ancestor)
    .bind(&sha)
    .bind(bytes.len() as i64)
    .execute(&mut *c)
    .await?;
    sqlx::query("insert into family_ancestor_editor (ancestor_id, user_id) values ($1, $2)")
        .bind(ancestor)
        .bind(a.family.user("sam"))
        .execute(&mut *c)
        .await?;
    Ok((link, file, ancestor, evidence))
}

/// A link whose file was withdrawn stays current, only dormant: the file can come back and the link
/// shows again. So the relative keeps its evidence and the link keeps its editor whatever order the
/// file and the last link that shows leave in (#477).
#[tokio::test]
async fn a_dormant_link_keeps_the_relatives_evidence_and_editor_in_either_order() -> R {
    ownhealth_ingest_structured::register();
    for file_first in [true, false] {
        let a = app().await?;
        let (link, file, ancestor, evidence) = tomas_on_alex_and_sam(&a).await?;
        let sam = a.family.profile("sam");
        let shown: i64 = count(
            &a,
            "select count(*) from family_link_visible where ancestor_id = $1",
            ancestor,
        )
        .await?;
        assert_eq!(shown, 2, "positive control: Alex and Sam both show Tomás");
        let retract_file = async {
            let (status, body) = send(
                &a,
                "sam",
                "POST",
                &format!("/documents/{file}/retract"),
                Some(json!({"reason": "synthetic withdrawal"})),
            )
            .await?;
            anyhow::ensure!(status == StatusCode::OK, "{body}");
            Ok::<_, anyhow::Error>(())
        };
        let unlink_alex = async {
            let (status, body) = send(&a, "alex", "DELETE", &format!("/profiles/alex/family/{link}"), None).await?;
            anyhow::ensure!(status == StatusCode::OK, "{body}");
            Ok::<_, anyhow::Error>(())
        };
        if file_first {
            retract_file.await?;
            unlink_alex.await?;
        } else {
            unlink_alex.await?;
            retract_file.await?;
        }
        // positive control: Sam's link is current and shows nowhere, so only its currency keeps it
        let dormant: (i64, i64) = sqlx::query_as(
            "select (select count(*) from family_member where profile_id = $1 and ancestor_id = $2
                     and status = 'current' and unlinked_at is null),
                    (select count(*) from family_link_visible where ancestor_id = $2)",
        )
        .bind(sam)
        .bind(ancestor)
        .fetch_one(&a.db.pool)
        .await?;
        assert_eq!(dormant, (1, 0), "file first: {file_first}");
        let kept = count(
            &a,
            "select count(*) from family_ancestor_document where id = $1 and revoked_at is null",
            evidence,
        )
        .await?;
        let editors = count(
            &a,
            "select count(*) from family_ancestor_editor where user_id = $1",
            a.family.user("sam"),
        )
        .await?;
        assert_eq!(
            (kept, editors),
            (1, 1),
            "a dormant link lost the evidence or the editor (file first: {file_first})"
        );
    }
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
                // the share waits on the history head the correction holds (a link takes it first,
                // #305 review finding 9), or on the ancestor
                "select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid))
                 and (query like '%oh_history_lock%' or query like '%from family_ancestor%for no key update%'))",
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

/// The answer of `call`, made while backend `holder` holds its locks, when it answers without waiting
/// behind them. A lock wait behind `holder` seen before the answer is an error, and so is no answer in
/// 60 s: an ordering check with a hang guard, never a wall-clock budget for "at once".
async fn answers_without_waiting_behind<T>(
    pool: &sqlx::PgPool,
    holder: i32,
    call: impl std::future::Future<Output = T>,
) -> anyhow::Result<T> {
    let waits = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where wait_event_type = 'Lock' \
                 and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if blocked {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::select! {
            biased;
            answer = call => Ok(answer),
            seen = waits => {
                seen?;
                anyhow::bail!("a lock wait behind backend {holder} came before the answer")
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no answer and no lock wait behind backend {holder} in 60 s"))?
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
    // Every approval takes the household's history head before the profile (#305 review, finding
    // 9), so tx_a does too, and the follow-up waits there.
    let mut tx_a = a.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx_a, a.family.household_id).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx, profile).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx, profile).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx, profile).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx, profile).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx, profile).await?;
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
    // the upload locks the profile and the import of a relative takes the history head: head first
    ownhealth_core::family::shared::lock_history(&mut tx_setup, household).await?;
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
    // the delete's own order: the household's history head, then the profile, as
    // `household::delete_profile` takes them (#305 review round 6)
    ownhealth_core::family::shared::lock_history_of_profile(&mut tx_del, profile).await?;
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
    manual_ancestor_with_evidence(&a).await?;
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
            "relationship":"GGRFTH", "deceased":true, "sex_at_birth":"unknown", "death_date":"1949",
            "notes":"Manual correction to the fictional register",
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
    let new_src = corrected["src"].as_str().expect("new source");
    let reasons: Vec<Option<String>> =
        sqlx::query_scalar("select distinct reason from family_authored_change where src_id = $1")
            .bind(new_src)
            .fetch_all(&mut *conn)
            .await?;
    assert_eq!(reasons, [Some("Matched synthetic certificate TR-9".to_owned())]);
    let source: (Uuid, String, Option<Uuid>) =
        sqlx::query_as("select profile_id, kind, document_id from src where id = $1")
            .bind(new_src)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(source, (alex, "manual".into(), None));
    let link_source: String = sqlx::query_scalar("select src_id from family_member where id = $1")
        .bind(row.id)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(link_source, old_src, "the link keeps the source it was created with");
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
    manual_ancestor_with_evidence(&a).await?;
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
        Some(json!({"relationship":"GGRFTH", "deceased":true, "sex_at_birth":"unknown", "death_date":"1949", "notes":"Synthetic correction", "shared_revision":original.ancestor_revision})),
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
    let (ancestor, _, _, _) = manual_ancestor_with_evidence(&a).await?;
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

    // The winner holds what every shared writer takes first: the household's history head, then
    // the ancestor.
    let mut winner = a.db.pool.begin().await?;
    family::shared::lock_history_of_profile(&mut winner, sam).await?;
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
    let mut conn = a.db.pool.acquire().await?;
    let now = family::list(&mut conn, sam, true).await?.pop().expect("Sam's link");
    assert_eq!(now.notes.as_deref(), Some("Sam's fictional correction"));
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
    let created = family::ancestors::create(&mut conn, &relative, &manual(lucia), "person", Some(alex)).await?;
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

/// A person relinks the relative from one dependent's profile to another: the link on Lucía
/// withdrawn, a link on Carmen. Alex guards both, so he still edits it.
#[tokio::test]
async fn a_creator_who_guards_the_destination_of_a_relink_between_dependents_still_edits() -> R {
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

async fn lucia_link(a: &App) -> anyhow::Result<Value> {
    let (status, family) = send(a, "alex", "GET", "/profiles/lucia/family", None).await?;
    anyhow::ensure!(status == StatusCode::OK, "{family}");
    Ok(family["items"][0].clone())
}

/// A FHIR file of a shared relative on `profile`: Tomás, tagged, who died in `died`.
async fn upload_tomas(a: &App, profile: Uuid, version: &str, died: &str) -> anyhow::Result<Uuid> {
    let tomas = json!({"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas", "resource": {
        "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
        "meta": {"versionId": version, "tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}});
    upload_relatives(a, profile, vec![tomas]).await
}

/// A FHIR file on `profile` with its Patient and the `relatives` entries.
async fn upload_relatives(a: &App, profile: Uuid, relatives: Vec<Value>) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    let mut c = a.db.pool.acquire().await?;
    let person = ownhealth_core::access::get_profile(&mut c, profile)
        .await?
        .expect("profile");
    let mut entry = vec![json!(
        {"resource": {"resourceType": "Patient", "id": "subject", "name": [{"text": person.display_name}],
            "birthDate": person.birth_date,
            "identifier": [{"system": "urn:synthetic-register", "value": "synthetic-preview"}]}})];
    entry.extend(relatives);
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": Uuid::new_v4().to_string(),
        "entry": entry});
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("relatives.json"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(profile),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    ownhealth_ingest_structured::fhir::import_fhir(&mut c, &a.rt.blobs, doc.id).await?;
    Ok(doc.id)
}

#[tokio::test]
async fn a_family_item_preview_lists_its_fields_and_approval_keeps_what_the_reviewer_keeps() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    // Alex's file makes the shared relative, so Alex is its editor; Lucía's newer version waits
    upload_tomas(&a, alex, "1", "1951").await?;
    let v2 = upload_tomas(&a, lucia, "2", "1952").await?;
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind like 'family_%' and status = 'open'",
    )
    .bind(v2)
    .fetch_one(&a.db.pool)
    .await?;
    let preview_uri = format!("/review/{item}/family-preview");
    let (status, preview) = send(&a, "alex", "GET", &preview_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let fields: Vec<&str> = preview["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["field"].as_str())
        .collect();
    assert_eq!(fields, ["death"], "{preview}");
    assert_eq!(preview["candidates"][0]["display_name"], "Tomás Ortega", "{preview}");
    let digest = preview["digest"].as_str().expect("digest").to_string();
    let (status, body) = send(
        &a,
        "alex",
        "GET",
        &format!("{preview_uri}?ancestor_id=not-a-uuid"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let accept = json!({"edits": {"choices": {"death": "keep"}, "digest_seen": digest}});
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(accept)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, list) = send(&a, "alex", "GET", "/profiles/lucia/family", None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    let tomas = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["relationship"] == "GGRFTH")
        .expect("Tomás on Lucía");
    assert_eq!(tomas["death_date"], "1951", "the kept value stays: {tomas}");
    Ok(())
}

/// An adoption tells the reviewer which parent links it drops (#328 review round 5, Gemini 4): the
/// family preview lists the link that would make the shared relative its own ancestor, and the
/// accept answer lists the link it dropped.
#[tokio::test]
async fn an_adoption_answers_with_the_parent_links_it_dropped() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    upload_tomas(&a, alex, "1", "1951").await?;
    let plain = json!({"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas-plain", "resource": {
        "resourceType": "FamilyMemberHistory", "id": "tomas-plain", "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]}}});
    let doc = upload_relatives(&a, alex, vec![plain]).await?;
    let (item, local): (Uuid, String) = sqlx::query_as(
        "select id, payload->>'member_id' from review_item where document_id = $1 and kind = 'family_adopt' \
         and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    let local: Uuid = local.parse()?;
    let mut c = a.db.pool.acquire().await?;
    let endpoint = family::list(&mut c, alex, true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id.is_some())
        .expect("the shared relative")
        .id;
    // the endpoint is the parent of a grandfather Alex typed, who is the parent of the local relative
    let middle = family::add(
        &mut c,
        &MemberIn::new(alex, "PGRFTH"),
        &manual(alex),
        "person",
        None,
        None,
    )
    .await?
    .id;
    let edge = |from: Uuid, to: Uuid| family::EdgeIn {
        profile_id: alex,
        from_member_id: from,
        to_member_id: Some(to),
        relationship: "parent_of".into(),
    };
    family::add_edge(&mut c, &edge(endpoint, middle), &manual(alex), "person", None).await?;
    let closing = family::add_edge(&mut c, &edge(middle, local), &manual(alex), "person", None)
        .await?
        .id;
    drop(c);
    let (status, preview) = send(&a, "alex", "GET", &format!("/review/{item}/family-preview"), None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(
        preview["dropped_edges"][0]["id"],
        json!(closing),
        "the preview names the link the adoption drops: {preview}"
    );
    let accept = json!({"edits": {"digest_seen": preview["digest"]}});
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(accept)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["dropped_edges"],
        json!([closing]),
        "the accept answer names the link it dropped: {body}"
    );
    // the item itself never lists them: only the approval's answer does, filtered for its reader
    // (#328 review round 15)
    let (status, shown) = send(&a, "alex", "GET", &format!("/review/{item}"), None).await?;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(shown["payload"].get("dropped_edges").is_none(), "{shown}");
    Ok(())
}

/// An adoption approval checks the parent links it drops against the preview (#328 review round
/// 14): a link drawn after a preview that dropped none makes the approval drop one, so the approval
/// answers 409 and changes nothing; the new preview names the drop and its digest approves.
#[tokio::test]
async fn an_adoption_whose_dropped_links_changed_after_the_preview_is_sent_back() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    upload_tomas(&a, alex, "1", "1951").await?;
    let plain = json!({"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas-plain", "resource": {
        "resourceType": "FamilyMemberHistory", "id": "tomas-plain", "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]}}});
    let doc = upload_relatives(&a, alex, vec![plain]).await?;
    let (item, local): (Uuid, String) = sqlx::query_as(
        "select id, payload->>'member_id' from review_item where document_id = $1 and kind = 'family_adopt' \
         and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?;
    let local: Uuid = local.parse()?;
    let mut c = a.db.pool.acquire().await?;
    let endpoint = family::list(&mut c, alex, true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id.is_some())
        .expect("the shared relative")
        .id;
    let middle = family::add(
        &mut c,
        &MemberIn::new(alex, "PGRFTH"),
        &manual(alex),
        "person",
        None,
        None,
    )
    .await?
    .id;
    let edge = |from: Uuid, to: Uuid| family::EdgeIn {
        profile_id: alex,
        from_member_id: from,
        to_member_id: Some(to),
        relationship: "parent_of".into(),
    };
    let moving = family::add_edge(&mut c, &edge(middle, local), &manual(alex), "person", None)
        .await?
        .id;
    drop(c);
    let uri = format!("/review/{item}/family-preview");
    let (status, seen) = send(&a, "alex", "GET", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["dropped_edges"], json!([]), "nothing drops yet: {seen}");

    // after the preview, the endpoint becomes the grandfather's parent: moving the grandfather's link
    // to the endpoint would now close a cycle
    let mut c = a.db.pool.acquire().await?;
    family::add_edge(&mut c, &edge(endpoint, middle), &manual(alex), "person", None).await?;
    drop(c);
    let stale = json!({"edits": {"digest_seen": seen["digest"]}});
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(stale)).await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the drops differ from the preview: {body}"
    );
    let mut c = a.db.pool.acquire().await?;
    let kept: (String, String) = sqlx::query_as(
        "select (select status from family_edge where id = $1), (select status from family_member where id = $2)",
    )
    .bind(moving)
    .bind(local)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        kept,
        ("current".to_string(), "current".to_string()),
        "the sent-back approval changed nothing"
    );
    drop(c);

    let (status, now) = send(&a, "alex", "GET", &uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{now}");
    assert_eq!(now["dropped_edges"][0]["id"], json!(moving), "{now}");
    assert!(now["digest"] != seen["digest"], "the digest covers the drops");
    let accept = json!({"edits": {"digest_seen": now["digest"]}});
    let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(accept)).await?;
    assert_eq!(status, StatusCode::OK, "the unchanged plan approves: {body}");
    assert_eq!(body["dropped_edges"], json!([moving]), "{body}");
    Ok(())
}

/// A direct parent link between the local relative and the shared one, drawn after the preview, is a
/// link the adoption drops (#328 review round 15): it would join the relative to itself, so the
/// stale approval answers 409, and the new preview and the accept answer name it.
#[tokio::test]
async fn an_adoption_reports_a_direct_link_drawn_after_its_preview() -> R {
    ownhealth_ingest_structured::register();
    for endpoint_is_parent in [true, false] {
        let a = app().await?;
        let alex = a.family.profile("alex");
        upload_tomas(&a, alex, "1", "1951").await?;
        let plain = json!({"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas-plain", "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas-plain", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]}}});
        let doc = upload_relatives(&a, alex, vec![plain]).await?;
        let (item, local): (Uuid, String) = sqlx::query_as(
            "select id, payload->>'member_id' from review_item where document_id = $1 and kind = 'family_adopt' \
             and status = 'open'",
        )
        .bind(doc)
        .fetch_one(&a.db.pool)
        .await?;
        let local: Uuid = local.parse()?;
        let uri = format!("/review/{item}/family-preview");
        let (status, seen) = send(&a, "alex", "GET", &uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{seen}");
        assert_eq!(seen["dropped_edges"], json!([]), "nothing drops yet: {seen}");
        let mut c = a.db.pool.acquire().await?;
        let endpoint = family::list(&mut c, alex, true)
            .await?
            .into_iter()
            .find(|m| m.ancestor_id.is_some())
            .expect("the shared relative")
            .id;
        let (from, to) = if endpoint_is_parent {
            (endpoint, local)
        } else {
            (local, endpoint)
        };
        let direct = family::add_edge(
            &mut c,
            &family::EdgeIn {
                profile_id: alex,
                from_member_id: from,
                to_member_id: Some(to),
                relationship: "parent_of".into(),
            },
            &manual(alex),
            "person",
            None,
        )
        .await?
        .id;
        drop(c);
        let stale = json!({"edits": {"digest_seen": seen["digest"]}});
        let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(stale)).await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "the drops differ from the preview: {body}"
        );
        let (status, now) = send(&a, "alex", "GET", &uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{now}");
        assert_eq!(now["dropped_edges"][0]["id"], json!(direct), "{now}");
        let accept = json!({"edits": {"digest_seen": now["digest"]}});
        let (status, body) = send(&a, "alex", "POST", &format!("/review/{item}/accept"), Some(accept)).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["dropped_edges"], json!([direct]), "{body}");
    }
    Ok(())
}

/// The open family item of `doc`.
async fn family_item_of(a: &App, doc: Uuid) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind like 'family_%' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.db.pool)
    .await?)
}

/// Mark `doc` as holding a sensitive resource besides its relatives.
async fn make_sensitive(a: &App, doc: Uuid) -> R {
    sqlx::query("update document set flags = flags || '{\"sensitive\": true}' where id = $1")
        .bind(doc)
        .execute(&a.db.pool)
        .await?;
    Ok(())
}

/// Sam keeps ordinary records access to `profile` and loses sensitive access.
async fn sam_reads_no_sensitive(a: &App, profile: Uuid) -> R {
    let mut c = a.db.pool.acquire().await?;
    let cats = scope_set(["read:summary", "read:records"]);
    set_grant(
        &mut c,
        a.family.user("sam"),
        profile,
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    Ok(())
}

/// Finding 1 of the #305 review: a family item shows only to a reviewer who may read what it
/// carries. Its payload never names a shared relative; a preview of a target the reviewer may not
/// see answers as for a missing one, with no id; and an item whose file is sensitive shows to a
/// reviewer without sensitive access in no list, detail or preview.
#[tokio::test]
async fn a_family_item_shows_only_what_its_reviewer_may_read() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let first = upload_tomas(&a, alex, "1", "1951").await?;
    let v2 = upload_tomas(&a, lucia, "2", "1952").await?;
    let item = family_item_of(&a, v2).await?;
    let ancestor: Uuid = sqlx::query_scalar("select id from family_ancestor where household_id = $1")
        .bind(a.family.household_id)
        .fetch_one(&a.db.pool)
        .await?;
    sam_reads_no_sensitive(&a, lucia).await?;
    let preview_uri = format!("/review/{item}/family-preview");

    // the target is sensitive through Alex's file: Sam sees the item, never the target
    make_sensitive(&a, first).await?;
    let (status, list) = send(&a, "sam", "GET", "/review?profile=lucia", None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(list.to_string().contains(&item.to_string()), "{list}");
    assert!(!list.to_string().contains(&ancestor.to_string()), "{list}");
    let (status, preview) = send(&a, "sam", "GET", &preview_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(!preview.to_string().contains(&ancestor.to_string()), "{preview}");
    assert_eq!(preview["unavailable"], json!(true), "{preview}");
    assert_eq!(preview["candidates"], json!([]), "{preview}");
    let mut keys: Vec<&String> = preview.as_object().map(|o| o.keys().collect()).unwrap_or_default();
    keys.sort();
    assert_eq!(keys, ["candidates", "keep_digest", "unavailable"], "{preview}");
    // the hidden target by id, and an id that names nothing, answer alike
    for probe in [ancestor, Uuid::new_v4()] {
        let (status, other) = send(&a, "sam", "GET", &format!("{preview_uri}?ancestor_id={probe}"), None).await?;
        assert_eq!((status, &other), (StatusCode::OK, &preview), "{probe}");
    }
    // Alex reads it all
    let (status, full) = send(&a, "alex", "GET", &preview_uri, None).await?;
    assert_eq!(
        (status, full["ancestor_id"].clone()),
        (StatusCode::OK, json!(ancestor)),
        "{full}"
    );

    // Lucía's own file is sensitive: the item shows to Sam nowhere
    make_sensitive(&a, v2).await?;
    let (status, list) = send(&a, "sam", "GET", "/review?profile=lucia", None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(!list.to_string().contains(&item.to_string()), "{list}");
    let (status, _) = send(&a, "sam", "GET", &format!("/review/{item}"), None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&a, "sam", "GET", &preview_uri, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&a, "alex", "GET", &format!("/review/{item}"), None).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// Finding 4 of the #305 review: a shared relative made sensitive by a file behind it leaves a
/// caregiver without sensitive access everywhere: the list and a correction both answer as for a
/// missing relative, never with its facts or a version conflict.
#[tokio::test]
async fn a_relative_made_sensitive_by_its_file_is_gone_for_a_caregiver_without_sensitive_access() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let first = upload_tomas(&a, alex, "1", "1951").await?;
    sam_reads_no_sensitive(&a, alex).await?;
    let (_, list) = send(&a, "sam", "GET", "/profiles/alex/family", None).await?;
    let id = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["relationship"] == "GGRFTH")
        .and_then(|m| m["id"].as_str())
        .expect("Sam sees Tomás")
        .to_string();

    make_sensitive(&a, first).await?;
    let (_, list) = send(&a, "sam", "GET", "/profiles/alex/family", None).await?;
    assert_eq!(list["items"], json!([]), "{list}");
    let uri = format!("/profiles/alex/family/{id}");
    let edit = json!({"relationship": "GGRFTH", "deceased": true, "death_date": "1950"});
    let (status, body) = send(&a, "sam", "PUT", &uri, Some(edit)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(!body.to_string().contains("1951"), "{body}");
    let (_, list) = send(&a, "alex", "GET", "/profiles/alex/family", None).await?;
    assert!(list.to_string().contains(&id), "Alex reads it: {list}");
    Ok(())
}

/// Finding 9 of the #305 review: a file move takes the household's history head before it locks
/// the profiles or the document, so it never holds them while a family write holds the head and
/// waits for them.
#[tokio::test]
async fn a_file_move_waits_for_the_history_head_before_its_other_locks() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc = upload_tomas(&a, alex, "1", "1951").await?;
    let mut holder = a.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut holder, a.family.household_id).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);
    let rt = a.rt.clone();
    let uri = format!("/documents/{doc}/assign");
    let mover =
        tokio::spawn(
            async move { send_with_secret(rt, secret, "POST", &uri, Some(json!({"profile": "lucia"}))).await },
        );
    wait_for_any_lock_wait(&a.db.pool, pid).await?;
    // the move waits on the head and holds nothing a family write would wait for
    for (table, id) in [
        ("profile", alex),
        ("profile", a.family.profile("lucia")),
        ("document", doc),
    ] {
        let mut probe = a.db.pool.begin().await?;
        let free = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select 1 from {table} where id = $1 for update nowait"
        )))
        .bind(id)
        .execute(&mut *probe)
        .await;
        assert!(free.is_ok(), "{table} {id} is locked: {free:?}");
        probe.rollback().await?;
    }
    holder.rollback().await?;
    let (status, body) = mover.await??;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// A file move checks the shared relatives the file fed for conflicts, as a retraction does: when
/// the moved file held the value a reviewer chose, the values left behind disagree, and a conflict
/// asks someone to choose again (#305 review round 4, finding 3).
#[tokio::test]
async fn a_file_move_asks_about_the_conflict_it_leaves_behind() -> R {
    use ownhealth_core::family::intake;
    use ownhealth_core::review;
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia, user) = (
        a.family.profile("alex"),
        a.family.profile("lucia"),
        a.family.user("alex"),
    );
    // three servers' records of Tomás with three death years; the reviewer takes each newcomer's
    let tomas = |server: &str, died: &str| {
        json!({"fullUrl": format!("https://fhir.{server}.example/r4/FamilyMemberHistory/tomas"), "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}})
    };
    upload_relatives(&a, alex, vec![tomas("one", "1951")]).await?;
    let mut c = a.db.pool.acquire().await?;
    let mut decided = None;
    for (profile, server, died) in [(lucia, "two", "1950"), (alex, "three", "1949")] {
        let doc = upload_relatives(&a, profile, vec![tomas(server, died)]).await?;
        let id: Uuid = sqlx::query_scalar(
            "select id from review_item where document_id = $1 and kind = 'family_link' and status = 'open'",
        )
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
        let item = review::get_item(&mut c, id).await?.expect("link item");
        let digest = intake::preview(&mut c, &item, user, None).await?["digest"].clone();
        // each approval in its own transaction, as the review route runs it: the caller owns it
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        review::accept(
            &mut tx,
            id,
            user,
            Some(&json!({"digest_seen": digest, "choices": {"death": "take"}})),
        )
        .await?;
        tx.commit().await?;
        decided = Some(doc);
    }
    let decided = decided.expect("the deciding file");
    let conflicts = "select count(*) from review_item where kind = 'family_conflict' and status = 'open'";
    let before: i64 = sqlx::query_scalar(conflicts).fetch_one(&mut *c).await?;
    assert_eq!(before, 0, "positive control: the chosen value settles the relative");

    // the file that decided moves to Lucía; its re-import has not run yet
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{decided}/assign"),
        Some(json!({"profile": "lucia"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    // a death conflict about Tomás on each profile that still shows him, and nothing else
    let ancestor: Uuid = sqlx::query_scalar(
        "select distinct ancestor_id from family_member where profile_id = $1 and ancestor_id is not null",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    let showing: Vec<Uuid> = sqlx::query_scalar(
        "select distinct profile_id from family_link_visible where ancestor_id = $1 order by profile_id",
    )
    .bind(ancestor)
    .fetch_all(&mut *c)
    .await?;
    assert!(!showing.is_empty(), "positive control: Tomás still shows somewhere");
    let asked: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "select profile_id, payload->>'ancestor_id', payload->'fields' from review_item \
         where kind = 'family_conflict' and status = 'open' order by profile_id",
    )
    .fetch_all(&mut *c)
    .await?;
    let want: Vec<(Uuid, String, Value)> = showing
        .iter()
        .map(|p| (*p, ancestor.to_string(), json!(["death"])))
        .collect();
    assert_eq!(asked, want, "1951 and 1950 disagree and nobody chose between them");
    Ok(())
}

/// Tomás from three servers with three death years: Alex's file, then Lucía's, then one on
/// `decider` whose value the reviewer took each time. Answers the deciding file and Tomás.
async fn tomas_decided_on(a: &App, decider: Uuid) -> anyhow::Result<(Uuid, Uuid)> {
    use ownhealth_core::family::intake;
    use ownhealth_core::review;
    let (alex, lucia, user) = (
        a.family.profile("alex"),
        a.family.profile("lucia"),
        a.family.user("alex"),
    );
    let tomas = |server: &str, died: &str| {
        json!({"fullUrl": format!("https://fhir.{server}.example/r4/FamilyMemberHistory/tomas"), "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}})
    };
    upload_relatives(a, alex, vec![tomas("one", "1951")]).await?;
    let mut c = a.db.pool.acquire().await?;
    let mut decided = None;
    for (profile, server, died) in [(lucia, "two", "1950"), (decider, "three", "1949")] {
        let doc = upload_relatives(a, profile, vec![tomas(server, died)]).await?;
        let id: Uuid = sqlx::query_scalar(
            "select id from review_item where document_id = $1 and kind = 'family_link' and status = 'open'",
        )
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
        let item = review::get_item(&mut c, id).await?.expect("link item");
        let digest = intake::preview(&mut c, &item, user, None).await?["digest"].clone();
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        review::accept(
            &mut tx,
            id,
            user,
            Some(&json!({"digest_seen": digest, "choices": {"death": "take"}})),
        )
        .await?;
        tx.commit().await?;
        decided = Some(doc);
    }
    let open: i64 =
        sqlx::query_scalar("select count(*) from review_item where kind = 'family_conflict' and status = 'open'")
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(open, 0, "positive control: the chosen value settles the relative");
    let ancestor: Uuid = sqlx::query_scalar(
        "select distinct ancestor_id from family_member where profile_id = $1 and ancestor_id is not null",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    Ok((decided.expect("the deciding file"), ancestor))
}

/// A profile delete takes the profile's files out of the shared history, as a file move does, so it
/// checks the relatives they fed for conflicts: when the deleted profile's file held the value a
/// reviewer chose, the values left behind disagree, and each profile that still shows the relative
/// is asked to choose again (#476).
#[tokio::test]
async fn a_profile_delete_asks_about_the_conflict_its_files_leave_behind() -> R {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let (decided, ancestor) = tomas_decided_on(&a, carmen).await?;
    let on_carmen: i64 =
        sqlx::query_scalar("select count(*) from family_publication where document_id = $1 and profile_id = $2")
            .bind(decided)
            .bind(carmen)
            .fetch_one(&a.db.pool)
            .await?;
    assert!(on_carmen > 0, "positive control: Carmen's file decided");

    let mut tx = a.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, carmen).await?;
    tx.commit().await?;
    let showing: Vec<Uuid> = sqlx::query_scalar(
        "select distinct profile_id from family_link_visible where ancestor_id = $1 order by profile_id",
    )
    .bind(ancestor)
    .fetch_all(&a.db.pool)
    .await?;
    assert!(!showing.is_empty(), "positive control: Tomás still shows somewhere");
    let asked: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "select profile_id, payload->>'ancestor_id', payload->'fields' from review_item \
         where kind = 'family_conflict' and status = 'open' order by profile_id",
    )
    .fetch_all(&a.db.pool)
    .await?;
    let want: Vec<(Uuid, String, Value)> = showing
        .iter()
        .map(|p| (*p, ancestor.to_string(), json!(["death"])))
        .collect();
    assert_eq!(asked, want, "1951 and 1950 disagree and nobody chose between them");
    Ok(())
}

/// A profile delete that takes away one side of a dispute closes the items that asked about it:
/// the files left agree, so the question on the other profile is settled (#476).
#[tokio::test]
async fn a_profile_delete_settles_the_conflict_its_files_caused() -> R {
    use ownhealth_core::family::intake::SETTLED;
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let (decided, ancestor) = tomas_decided_on(&a, alex).await?;
    // the deciding file is withdrawn: Alex's 1951 and Lucía's 1950 disagree, and both are asked
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{decided}/retract"),
        Some(json!({"reason": "synthetic withdrawal"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let asked: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select profile_id, id from review_item where kind = 'family_conflict' and status = 'open' \
         and payload->>'ancestor_id' = $1::text order by profile_id",
    )
    .bind(ancestor)
    .fetch_all(&a.db.pool)
    .await?;
    let mut both = vec![alex, lucia];
    both.sort();
    let profiles: Vec<Uuid> = asked.iter().map(|(p, _)| *p).collect();
    assert_eq!(profiles, both, "positive control: both profiles are asked");
    let alex_item = asked
        .iter()
        .find(|(p, _)| *p == alex)
        .map(|(_, i)| *i)
        .expect("Alex's item");

    let mut tx = a.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, lucia).await?;
    tx.commit().await?;
    let left: (String, Option<String>) =
        sqlx::query_as("select status, decision_reason from review_item where id = $1")
            .bind(alex_item)
            .fetch_one(&a.db.pool)
            .await?;
    assert_eq!(
        left,
        ("rejected".to_string(), Some(SETTLED.to_string())),
        "only Alex's 1951 is left, so nothing is in dispute"
    );
    Ok(())
}

/// Every write of the shared history advances the household's history head in its own transaction,
/// so a family read inside a read committed transaction, which trusts equal heads before and after its
/// statements, sees it: an unlink of a shared relative and a profile delete that takes that profile's
/// link, placement and publication with it (#305 review round 6, finding 2).
#[tokio::test]
async fn an_unlink_and_a_profile_delete_move_the_history_head() -> R {
    use ownhealth_core::family::shared::Snapshot;
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let tomas = |server: &str| {
        json!({"fullUrl": format!("https://fhir.{server}.example/r4/FamilyMemberHistory/tomas"), "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}})
    };
    upload_relatives(&a, alex, vec![tomas("one")]).await?;
    upload_relatives(&a, lucia, vec![tomas("two")]).await?;
    let mut c = a.db.pool.acquire().await?;
    let placements: i64 = sqlx::query_scalar("select count(*) from family_document_placement where profile_id = $1")
        .bind(lucia)
        .fetch_one(&mut *c)
        .await?;
    assert!(placements > 0, "positive control: Lucía's file is part of the history");
    let endpoint: Uuid = sqlx::query_scalar(
        "select id from family_member where profile_id = $1 and ancestor_id is not null and status = 'current'",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;

    let mut reader = a.db.pool.acquire().await?;
    let mut read = sqlx::Connection::begin(&mut *reader).await?;
    let mut snapshot = Snapshot::begin(&mut read, &[a.family.household_id]).await?;
    assert!(snapshot.settled().await?, "positive control: nothing wrote");
    family::retract(&mut c, endpoint, "synthetic unlink").await?;
    assert!(
        !snapshot.settled().await?,
        "an unlink left the history head where it was"
    );
    let mut delete = sqlx::Connection::begin(&mut *c).await?;
    ownhealth_auth::household::delete_profile(&mut delete, lucia).await?;
    delete.commit().await?;
    assert!(
        !snapshot.settled().await?,
        "a profile delete left the history head where it was"
    );
    snapshot.finish().await?;
    read.rollback().await?;
    Ok(())
}

/// Round 3 of the #305 review, finding 4: a move that found its file untracked and took no history
/// head starts over with the head first when a first family import adds the file's placements
/// before the move holds its locks. It lets go of the profiles and the file and waits on the head
/// holding none of them, as a retraction does.
#[tokio::test]
async fn a_file_tracked_while_its_move_locks_puts_the_head_first() -> R {
    use ownhealth_core::testing::{arm, disarm};
    const POINT: &str = "family.document_event.untracked";
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    // a family file with no relative yet: no placement, so the move takes no head
    let doc = upload_relatives(&a, alex, Vec::new()).await?;
    let mut c = a.db.pool.acquire().await?;
    assert!(
        !family::intake::tracked(&mut c, doc).await?,
        "positive control: the file starts untracked"
    );
    let secret = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;

    let point = arm(POINT, doc);
    let rt = a.rt.clone();
    let uri = format!("/documents/{doc}/assign");
    let mut mover =
        tokio::spawn(
            async move { send_with_secret(rt, secret, "POST", &uri, Some(json!({"profile": "lucia"}))).await },
        );
    ownhealth_core::testing::reached(POINT, doc, &point, &mut mover, std::time::Duration::from_secs(60)).await?;
    disarm(POINT, doc);
    // the first family import commits the file's placement meanwhile
    sqlx::query(
        "insert into family_document_placement (document_id, generation, household_id, profile_id, opened_in)
         select id, 1, household_id, profile_id, 1 from document where id = $1",
    )
    .bind(doc)
    .execute(&mut *c)
    .await?;
    // a family write holds the head
    let mut holder = a.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut holder, a.family.household_id).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    point.resume.notify_one();
    wait_for_any_lock_wait(&a.db.pool, pid).await?;
    // the move waits on the head and holds nothing a family write would wait for
    for (table, id) in [("profile", alex), ("profile", lucia), ("document", doc)] {
        let mut probe = a.db.pool.begin().await?;
        let free = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select 1 from {table} where id = $1 for update nowait"
        )))
        .bind(id)
        .execute(&mut *probe)
        .await;
        assert!(free.is_ok(), "{table} {id} is locked: {free:?}");
        probe.rollback().await?;
    }
    holder.rollback().await?;
    let (status, body) = mover.await??;
    assert_eq!(status, StatusCode::OK, "{body}");
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(owner, Some(lucia));
    Ok(())
}

/// Round 3 of the #305 review, finding 1: an accept checks its caller before it waits on the
/// household's history head, for every kind that takes the head. A caller from another household
/// gets the answer an unknown id gets, at once, while a family write holds the head.
#[tokio::test]
async fn an_accept_checks_its_caller_before_the_history_head_whatever_the_kind() -> R {
    use ownhealth_core::documents::import_transfer;
    use ownhealth_core::review::{self, ReviewItemIn};
    use std::time::Duration;
    let a = app().await?;
    let alex = a.family.profile("alex");
    let mut c = a.db.pool.acquire().await?;
    let other = create_rivera_family(&mut c, &format!("Other {}", ownhealth_core::ids::token_hex(3))).await?;
    let outsider = create_session(&mut c, other.user("alex"), None, None, "passkey").await?;
    let member = json!({"projection": "family_member"});
    let kinds = [
        ("fhir_unmapped", member, None),
        (ownhealth_core::gedcom::KIND, json!({}), None),
        ("agent_proposal", json!({}), None),
        (review::MCP_CHANGE_KIND, json!({}), None),
        (review::MCP_CHANGE_KIND, json!({}), Some(import_transfer::REF_TABLE)),
        ("document_identity", json!({}), None),
    ];
    let mut items = Vec::new();
    for (kind, payload, ref_table) in kinds {
        let item = ReviewItemIn {
            kind: kind.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            payload,
            ref_table: ref_table.map(Into::into),
            ..ReviewItemIn::default()
        };
        items.push((kind, review::create_item(&mut c, &item).await?));
    }
    drop(c);

    let mut holder = a.db.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut holder, a.family.household_id).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let accept = |secret: String, id: Uuid| {
        let rt = a.rt.clone();
        async move { send_with_secret(rt, secret, "POST", &format!("/review/{id}/accept"), Some(json!({}))).await }
    };
    let missing = answers_without_waiting_behind(&a.db.pool, pid, accept(outsider.clone(), Uuid::new_v4()))
        .await
        .context("an unknown id: the outsider waited on the history head")??;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{}", missing.1);
    for (kind, id) in &items {
        let got = answers_without_waiting_behind(&a.db.pool, pid, accept(outsider.clone(), *id))
            .await
            .with_context(|| format!("{kind}: the outsider waited on the history head"))??;
        assert_eq!(got, missing, "{kind}");
    }
    // positive control: Alex, who may accept the first item, waits on the head
    let mut c = a.rt.pool.acquire().await?;
    let owner = create_session(&mut c, a.family.user("alex"), None, None, "passkey").await?;
    drop(c);
    let waiter = tokio::spawn(accept(owner, items[0].1));
    wait_for_any_lock_wait(&a.db.pool, pid).await?;
    holder.rollback().await?;
    tokio::time::timeout(Duration::from_secs(10), waiter).await???;
    Ok(())
}

/// Round 5 of the #305 review, finding 2: a `document_identity` item opened while its file had no
/// profile names only its household. Its accept can still move a file that feeds shared relatives,
/// so it takes the household's history head before the move's profile locks: a debug build refuses
/// the head after them, and a release build could deadlock with a move that holds the head.
#[tokio::test]
async fn an_unassigned_identity_item_takes_the_history_head_before_its_move() -> R {
    use ownhealth_core::review::{self, ReviewItemIn};
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let tomas = json!({"fullUrl": "https://fhir.one.example/r4/FamilyMemberHistory/tomas", "resource": {
        "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": "1951",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
        "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}});
    let doc = upload_relatives(&a, alex, vec![tomas]).await?;
    let mut c = a.db.pool.acquire().await?;
    assert!(
        family::intake::tracked(&mut c, doc).await?,
        "positive control: the file feeds the shared path"
    );
    let id = review::create_item(
        &mut c,
        &ReviewItemIn {
            kind: "document_identity".into(),
            household_id: Some(a.family.household_id),
            profile_id: None,
            document_id: Some(doc),
            reasons: vec!["synthetic: the file named nobody when it arrived".into()],
            payload: json!({"suggested_profile_id": lucia}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(c);
    let uri = format!("/review/{id}/accept");
    let (status, receipt) = send(&a, "alex", "POST", &uri, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let mut c = a.db.pool.acquire().await?;
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(owner, Some(lucia));
    Ok(())
}

/// A shared relative reaches a child's profile that has no login, when the caller is its guardian, so
/// one copy of the relative serves every descendant (#413). A profile the caller only cares for stays
/// out of reach, and a profile with no login cannot become an editor.
#[tokio::test]
async fn a_guardian_shares_a_relative_with_a_managed_profile_without_a_login() -> R {
    let a = app().await?;
    let body = json!({
        "relationship": "FTH", "shared": true, "display_name": "Ansel Valegrove",
        "born_date": "1950-03", "death_date": "2020"
    });
    let (status, created) = send(&a, "alex", "POST", "/profiles/alex/family", Some(body)).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("created link id");
    let share = format!("/profiles/alex/family/{id}/descendants");

    // carmen has no login and alex only cares for her: no share
    let (status, reply) = send(
        &a,
        "alex",
        "POST",
        &share,
        Some(json!({"profile": "carmen", "relationship": "HUSB"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert_eq!(
        send(&a, "alex", "GET", "/profiles/carmen/family", None).await?.1["items"],
        json!([])
    );

    // lucia has no login and alex is her guardian: no editor for her, but the link goes through
    let editor = json!({"profile": "lucia", "relationship": "PGRFTH", "editor": true});
    let (status, reply) = send(&a, "alex", "POST", &share, Some(editor)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(
        send(&a, "alex", "GET", "/profiles/lucia/family", None).await?.1["items"],
        json!([])
    );
    let (status, reply) = send(
        &a,
        "alex",
        "POST",
        &share,
        Some(json!({"profile": "lucia", "relationship": "PGRFTH"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    let (status, lucia) = send(&a, "alex", "GET", "/profiles/lucia/family", None).await?;
    assert_eq!(status, StatusCode::OK, "{lucia}");
    let row = &lucia["items"][0];
    assert_eq!(row["relationship"], "PGRFTH");
    assert_eq!(row["display_name"], "Ansel Valegrove");
    assert_ne!(row["id"], created["id"]);
    // sam, lucia's other guardian, reads the same one relative there
    let (_, from_sam) = send(&a, "sam", "GET", "/profiles/lucia/family", None).await?;
    assert_eq!(from_sam["items"][0]["id"], row["id"]);

    // a correction from alex's link reaches lucia's: one copy, not two
    let change = json!({
        "relationship": "FTH", "shared_revision": created["shared_revision"],
        "display_name": "Ansel Valegrove", "deceased": true, "notes": "Corrected once for everyone."
    });
    let (status, edited) = send(&a, "alex", "PUT", &format!("/profiles/alex/family/{id}"), Some(change)).await?;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let (_, lucia) = send(&a, "alex", "GET", "/profiles/lucia/family", None).await?;
    assert_eq!(lucia["items"][0]["notes"], "Corrected once for everyone.");
    Ok(())
}

/// A guardian's own grant still manages the profile while the guardian also holds an open
/// break-glass request on it: the emergency access adds reads, it does not take the grant away.
#[tokio::test]
async fn a_guardian_with_an_open_emergency_request_still_shares_with_a_managed_profile() -> R {
    let a = app().await?;
    let (lucia, alex) = (a.family.profile("lucia"), a.family.user("alex"));
    sqlx::query("insert into break_glass_contact (profile_id, contact_user_id) values ($1, $2)")
        .bind(lucia)
        .bind(alex)
        .execute(&a.db.pool)
        .await?;
    sqlx::query(
        "insert into break_glass_request (profile_id, contact_user_id, categories, reason, requested_at, \
         activates_at, owner_feed_at, status, activated_at, expires_at) \
         values ($1, $2, array['read:summary'], 'Test request', now() - interval '3 days', \
         now() - interval '1 day', now() - interval '2 days', 'active', now() - interval '1 day', \
         now() + interval '13 days')",
    )
    .bind(lucia)
    .bind(alex)
    .execute(&a.db.pool)
    .await?;
    let (id, ancestor) = shared_relative_of_alex(&a).await?;
    let share = format!("/profiles/alex/family/{id}/descendants");
    let (status, reply) = send(
        &a,
        "alex",
        "POST",
        &share,
        Some(json!({"profile": "lucia", "relationship": "PGRFTH"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    assert_eq!(links_on(&a, lucia, ancestor).await?, 1);
    Ok(())
}

/// Alex's shared relative, ready to share on: its link id and its ancestor.
async fn shared_relative_of_alex(a: &App) -> anyhow::Result<(String, Uuid)> {
    let body = json!({
        "relationship": "FTH", "shared": true, "display_name": "Orrin Talbrook",
        "born_date": "1948-07", "death_date": "2019"
    });
    let (status, created) = send(a, "alex", "POST", "/profiles/alex/family", Some(body)).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("created link id").to_string();
    let ancestor: Uuid = sqlx::query_scalar("select ancestor_id from family_member where id = $1")
        .bind(Uuid::parse_str(&id)?)
        .fetch_one(&a.db.pool)
        .await?;
    Ok((id, ancestor))
}

/// Wait until some backend waits on a lock `blocker` holds. False when `task` ends first: then it
/// never waited for `blocker`.
async fn waits_behind<T>(pool: &sqlx::PgPool, blocker: i32, task: &tokio::task::JoinHandle<T>) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
        )
        .bind(blocker)
        .fetch_one(pool)
        .await?;
        if blocked > 0 {
            return Ok(true);
        }
        if task.is_finished() {
            return Ok(false);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for a lock wait behind pid {blocker}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

async fn links_on(a: &App, profile: Uuid, ancestor: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'",
    )
    .bind(profile)
    .bind(ancestor)
    .fetch_one(&a.db.pool)
    .await?)
}

/// A share to a profile without a login rests on the caller's guardian grant on it. When that grant
/// is revoked while the share is on its way, the share waits for the revocation and is then refused,
/// as if it had come after it: no link reaches the profile the caller no longer manages.
#[tokio::test]
async fn a_share_to_a_managed_profile_waits_for_a_revocation_of_the_grant_and_is_refused() -> R {
    let a = app().await?;
    let (id, ancestor) = shared_relative_of_alex(&a).await?;
    let lucia = a.family.profile("lucia");
    let alex = a.family.user("alex");
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, alex, None, None, "passkey").await?;
    drop(c);

    // the revocation has run and not committed yet: the share still reads alex as lucia's guardian
    let mut revoke = a.db.pool.begin().await?;
    let revoker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *revoke)
        .await?;
    assert!(ownhealth_core::access::revoke_grant(&mut revoke, alex, lucia).await?);

    let (rt, uri) = (a.rt.clone(), format!("/profiles/alex/family/{id}/descendants"));
    let share = tokio::spawn(async move {
        let body = json!({"profile": "lucia", "relationship": "PGRFTH"});
        send_with_secret(rt, secret, "POST", &uri, Some(body)).await
    });
    assert!(
        waits_behind(&a.db.pool, revoker, &share).await?,
        "the share went through without waiting for the revocation of the grant it rests on"
    );
    revoke.commit().await?;

    let (status, reply) = share.await??;
    assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
    assert_eq!(links_on(&a, lucia, ancestor).await?, 0);
    Ok(())
}

/// The other order: a share that holds the caller's grant commits its link first, and the revocation
/// waits for it, then removes the grant.
#[tokio::test]
async fn a_revocation_waits_for_a_share_that_holds_the_grant() -> R {
    let a = app().await?;
    let (id, ancestor) = shared_relative_of_alex(&a).await?;
    let lucia = a.family.profile("lucia");
    let alex = a.family.user("alex");
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, alex, None, None, "passkey").await?;
    drop(c);

    // hold the share once it has its locks: the shared relative's row comes after the grant
    let mut gate = a.db.pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid() from family_ancestor where id = $1 for update")
        .bind(ancestor)
        .fetch_one(&mut *gate)
        .await?;
    let (rt, uri) = (a.rt.clone(), format!("/profiles/alex/family/{id}/descendants"));
    let share = tokio::spawn(async move {
        let body = json!({"profile": "lucia", "relationship": "PGRFTH"});
        send_with_secret(rt, secret, "POST", &uri, Some(body)).await
    });
    assert!(waits_behind(&a.db.pool, gate_pid, &share).await?, "share ended early");
    let sharer: i32 = sqlx::query_scalar(
        "select pid from pg_stat_activity where wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
    )
    .bind(gate_pid)
    .fetch_one(&a.db.pool)
    .await?;

    let pool = a.db.pool.clone();
    let revoke = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let revoked = ownhealth_core::access::revoke_grant(&mut tx, alex, lucia).await?;
        tx.commit().await?;
        anyhow::Ok(revoked)
    });
    assert!(
        waits_behind(&a.db.pool, sharer, &revoke).await?,
        "the revocation went through while a share still rested on the grant"
    );
    gate.rollback().await?;

    let (status, reply) = share.await??;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reply}");
    assert!(revoke.await??);
    assert_eq!(links_on(&a, lucia, ancestor).await?, 1);
    let grants: i64 = sqlx::query_scalar("select count(*) from profile_grant where user_id = $1 and profile_id = $2")
        .bind(alex)
        .bind(lucia)
        .fetch_one(&a.db.pool)
        .await?;
    assert_eq!(grants, 0);
    Ok(())
}

/// The family file that decided Tomás's death year moves from Alex to Lucía: deleting Lucía's
/// profile takes the file with it, and Alex keeps the review items it left him, with no link to the
/// deleted file.
#[tokio::test]
async fn deleting_the_profile_a_family_file_moved_to_keeps_the_former_profile_history() -> R {
    use ownhealth_core::family::intake;
    use ownhealth_core::review;
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let (alex, lucia, user) = (
        a.family.profile("alex"),
        a.family.profile("lucia"),
        a.family.user("alex"),
    );
    let tomas = |server: &str, died: &str| {
        json!({"fullUrl": format!("https://fhir.{server}.example/r4/FamilyMemberHistory/tomas"), "resource": {
            "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]}}})
    };
    upload_relatives(&a, alex, vec![tomas("one", "1951")]).await?;
    let mut c = a.db.pool.acquire().await?;
    let mut decided = None;
    for (profile, server, died) in [(lucia, "two", "1950"), (alex, "three", "1949")] {
        let doc = upload_relatives(&a, profile, vec![tomas(server, died)]).await?;
        let id: Uuid = sqlx::query_scalar(
            "select id from review_item where document_id = $1 and kind = 'family_link' and status = 'open'",
        )
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
        let item = review::get_item(&mut c, id).await?.expect("link item");
        let digest = intake::preview(&mut c, &item, user, None).await?["digest"].clone();
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        review::accept(
            &mut tx,
            id,
            user,
            Some(&json!({"digest_seen": digest, "choices": {"death": "take"}})),
        )
        .await?;
        tx.commit().await?;
        decided = Some(doc);
    }
    drop(c);
    let decided = decided.expect("the deciding file");
    let (status, body) = send(
        &a,
        "alex",
        "POST",
        &format!("/documents/{decided}/assign"),
        Some(json!({"profile": "lucia"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items: Vec<(Uuid, String)> =
        sqlx::query_as("select id, status from review_item where document_id = $1 and profile_id = $2 order by id")
            .bind(decided)
            .bind(alex)
            .fetch_all(&a.db.pool)
            .await?;
    assert!(!items.is_empty(), "the move left Alex no review item for the file");

    let mut tx = a.db.pool.begin().await?;
    let res = ownhealth_auth::household::delete_profile(&mut tx, lucia).await;
    assert!(
        res.is_ok(),
        "deleting the profile the family file moved to failed: {res:?}"
    );
    tx.commit().await?;

    let gone: bool = sqlx::query_scalar("select not exists (select 1 from document where id = $1)")
        .bind(decided)
        .fetch_one(&a.db.pool)
        .await?;
    assert!(gone, "the moved file outlived its profile");
    let ids: Vec<Uuid> = items.iter().map(|(id, _)| *id).collect();
    let kept: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "select id, status, document_id from review_item where id = any($1) and profile_id = $2 order by id",
    )
    .bind(&ids)
    .bind(alex)
    .fetch_all(&a.db.pool)
    .await?;
    let expected: Vec<(Uuid, String, Option<Uuid>)> = items.into_iter().map(|(id, s)| (id, s, None)).collect();
    assert_eq!(kept, expected, "Alex's review items changed or went with the file");
    Ok(())
}
