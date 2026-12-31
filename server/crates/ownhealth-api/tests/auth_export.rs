//! The export route and hard deletion of a profile and an account
//! (`tests/security/test_export_delete.py`; the zip's contents are tested with `export_profile`).

#[path = "auth_support.rs"]
mod support;

use std::collections::BTreeSet;

use axum::http::StatusCode;
use ownhealth_auth::testing::{sha256_hex, unzip};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, retract_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Value, json};
use support::Env;
use uuid::Uuid;

type R = anyhow::Result<()>;

fn obs(profile_id: Uuid, value: &str, day: &str) -> anyhow::Result<ObservationIn> {
    Ok(ObservationIn::from_json(json!({
        "profile_id": profile_id, "printed_name": "Colesterol LDL", "printed_value": value,
        "printed_unit": "mg/dL", "printed_ref_range": "< 130", "value_num": value, "ref_high": "130",
        "loinc": "13457-7", "alias_group": "ldl_c", "unit_ucum": "mg/dL", "value_canonical": value,
        "unit_canonical": "mg/dL", "derivation_version": "test", "effective_at": format!("{day}T08:00:00+00:00"),
    }))?)
}

/// A LabNorte PDF on `slug` (unique bytes unless `value` is given), a manual value retracted later,
/// and a read by Sam. Returns the blob hash.
async fn seed(env: &Env, slug: &str, value: Option<&str>) -> anyhow::Result<String> {
    let random = ownhealth_core::ids::token_hex(3);
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "14/05/1979",
        collected: "14/09/2026",
        report_id: "LN-T",
        pages: vec![vec![
            LabRow::new("Colesterol LDL", "97", "mg/dL", "< 130"),
            LabRow::new("Vitamina D", value.unwrap_or(&random), "ng/mL", "30 - 100").flagged("L"),
        ]],
    });
    let sha = env
        .rt
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let mut c = env.pool().acquire().await?;
    let pid = env.profile(slug);
    create_document(
        &mut c,
        &NewDocument {
            filename: Some("labnorte.pdf"),
            pages: Some(1),
            ..NewDocument::upload(
                env.fam().household_id,
                Some(pid),
                &sha,
                "application/pdf",
                pdf.len() as i64,
            )
        },
    )
    .await?;
    let manual = SrcRef::New(SrcIn::manual(Some(env.user("alex"))));
    let m = commit_observation(
        &mut c,
        &obs(pid, "101", "2026-10-01")?,
        &manual,
        CommitOptions::new("person"),
    )
    .await?;
    retract_observation(&mut c, m.id, "typed the wrong value").await?;
    commit_observation(
        &mut c,
        &obs(pid, "97", "2026-10-02")?,
        &manual,
        CommitOptions::new("person"),
    )
    .await?;
    write_audit(
        &mut c,
        &AuditEvent {
            actor_id: Some(env.user("sam")),
            profile_id: Some(pid),
            ..AuditEvent::new("user", "ui", "read")
        },
    )
    .await?;
    Ok(sha)
}

fn tmp_exports(env: &Env) -> usize {
    std::fs::read_dir(env.settings.data_dir.join("tmp"))
        .map(|d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("export-"))
                .count()
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn export_zip() -> R {
    let env = Env::new(true).await?;
    let sha = seed(&env, "alex", None).await?;
    let mut c = env.pool().acquire().await?;
    let sam_src = SrcRef::New(SrcIn::manual(Some(env.user("sam"))));
    commit_observation(
        &mut c,
        &obs(env.profile("sam"), "55", "2026-09-14")?,
        &sam_src,
        CommitOptions::new("person"),
    )
    .await?;
    drop(c);
    let body = json!({"fmt": "zip"});
    let r = env
        .stale(env.user("alex"))
        .await?
        .post("/api/profiles/alex/export", &body)
        .await?;
    assert_eq!(r.code(), "step_up_required");
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex.post("/api/profiles/alex/export", &json!({"fmt": "tar"})).await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    let r = alex.post("/api/profiles/alex/export", &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.header("content-type"), "application/zip");
    assert_eq!(r.header("cache-control"), "no-store");
    let today = chrono::Local::now().date_naive().format("%Y-%m-%d");
    assert_eq!(
        r.header("content-disposition"),
        format!("attachment; filename=\"ownhealth-alex-{today}.zip\"")
    );
    assert_eq!(r.header("content-length"), r.bytes.len().to_string());
    let z = unzip(&r.bytes)?;
    let manifest: Value = serde_json::from_slice(z.get("export-manifest.json").map_or(&[][..], Vec::as_slice))?;
    assert_eq!(
        (&manifest["format"], &manifest["profile"]["slug"]),
        (&json!("ownhealth.export/v1"), &json!("alex"))
    );
    for f in manifest["files"].as_array().into_iter().flatten() {
        let path = f["path"].as_str().unwrap_or_default();
        assert_eq!(
            Some(sha256_hex(z.get(path).map_or(&[][..], Vec::as_slice))),
            f["sha256"].as_str().map(str::to_string),
            "{path}"
        );
    }
    let names: BTreeSet<&str> = z.keys().map(String::as_str).collect();
    for n in [
        "fhir/Patient.ndjson",
        "fhir/Observation.ndjson",
        "fhir/DocumentReference.ndjson",
        "ownhealth/audit_event.ndjson",
    ] {
        assert!(names.contains(n), "{n}");
    }
    // the original upload, byte for byte
    let original = names
        .iter()
        .find(|n| n.starts_with(&format!("files/{sha}/")))
        .copied()
        .unwrap_or_default();
    assert_eq!(sha256_hex(z.get(original).map_or(&[][..], Vec::as_slice)), sha);
    // only Alex's data, and nothing about access control or tokens
    assert!(
        !names
            .iter()
            .any(|n| n.contains("api_token") || n.contains("profile_grant"))
    );
    let observations =
        String::from_utf8_lossy(z.get("fhir/Observation.ndjson").map_or(&[][..], Vec::as_slice)).to_string();
    assert!(!observations.contains(&env.profile("sam").to_string()));
    assert_eq!(observations.lines().count(), 2);
    // audited, and the temporary zip is gone
    let (via, bytes_out, args): (String, i32, String) = sqlx::query_as(
        "select via, bytes_out, args_summary from audit_event where action = 'export' and profile_id = $1",
    )
    .bind(env.profile("alex"))
    .fetch_one(env.pool())
    .await?;
    assert_eq!((via.as_str(), bytes_out as usize), ("export", r.bytes.len()));
    assert!(args.starts_with("fmt=zip;files="), "{args}");
    assert_eq!(tmp_exports(&env), 0);
    Ok(())
}

/// The document rows of an archive hold the breakdown of an import only when the caller may open every file of the
/// household (issue 631), and every kind of result in it. Alex manages this profile in all three cases.
#[tokio::test]
async fn i631_the_export_holds_the_breakdown_of_an_import_only_for_who_opens_every_file() -> R {
    let env = Env::new(true).await?;
    seed(&env, "alex", None).await?;
    let import = json!({"accepted": 1, "queued": 2, "skipped": 40, "reasons": {"duplicate": 40}});
    let changed = sqlx::query("update document set mime = 'application/fhir+json', flags = $2 where profile_id = $1")
        .bind(env.profile("alex"))
        .bind(json!({"import": import}))
        .execute(env.pool())
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    let every = ownhealth_core::access::all_scopes();
    let mut no_vitals = every.clone();
    assert!(no_vitals.remove("read:vitals"));
    let total = json!({"total": 43, "reasons": {}});
    for (case, carmens, told) in [
        ("the family's own grants", None, &total),
        ("every right but vital signs of Carmen", Some(&no_vitals), &total),
        ("every right", Some(&every), &import),
    ] {
        let mut c = env.pool().acquire().await?;
        let sams = carmens.map(|_| &every);
        for (slug, role, categories) in [("sam", "viewer", sams), ("carmen", "caregiver", carmens)] {
            let alex = env.user("alex");
            ownhealth_core::access::set_grant(&mut c, alex, env.profile(slug), role, categories, None, None).await?;
        }
        drop(c);
        let mut alex = env.as_user(env.user("alex")).await?;
        let r = alex.post("/api/profiles/alex/export", &json!({"fmt": "zip"})).await?;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
        let z = unzip(&r.bytes)?;
        let rows = z.get("ownhealth/document.ndjson").map_or(&[][..], Vec::as_slice);
        let row: Value = serde_json::from_slice(rows)?;
        assert_eq!(&row["flags"]["import"], told, "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_export_audit_leaves_no_zip_behind() -> R {
    let env = Env::new(true).await?;
    sqlx::raw_sql(
        "create function oh_test_refuse() returns trigger language plpgsql as \
         $$ begin if new.action = 'export' then raise exception 'audit store down'; end if; return new; end $$; \
         create trigger oh_test_refuse before insert on audit_event for each row execute function oh_test_refuse();",
    )
    .execute(env.pool())
    .await?;
    let r = env
        .as_user(env.user("alex"))
        .await?
        .post("/api/profiles/alex/export", &json!({"fmt": "zip"}))
        .await?;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(tmp_exports(&env), 0);
    Ok(())
}

#[tokio::test]
async fn delete_profile() -> R {
    let env = Env::new(true).await?;
    let sha = seed(&env, "alex", None).await?;
    assert!(
        env.rt
            .blobs
            .exists(ownhealth_core::blobs::BlobOwner::Profile(env.profile("alex")), &sha)
    );
    let mut c = env.pool().acquire().await?;
    let sam_src = SrcRef::New(SrcIn::manual(Some(env.user("sam"))));
    let sams = commit_observation(
        &mut c,
        &obs(env.profile("sam"), "55", "2026-09-14")?,
        &sam_src,
        CommitOptions::new("person"),
    )
    .await?;
    drop(c);
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(
        alex.delete("/api/profiles/alex?confirm=Alex").await?.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        alex.delete("/api/profiles/alex").await?.json["detail"][0]["loc"],
        json!(["query", "confirm"])
    );
    let r = env
        .as_user(env.user("sam"))
        .await?
        .delete("/api/profiles/alex?confirm=alex")
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = env
        .stale(env.user("alex"))
        .await?
        .delete("/api/profiles/alex?confirm=alex")
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = alex.delete("/api/profiles/alex?confirm=alex").await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(
        (&r.json["deleted"], &r.json["rows"]["observation"], &r.json["blobs"]),
        (&json!("alex"), &json!(2), &json!(1))
    );
    let pid = env.profile("alex");
    for (table, col) in [
        ("observation", "profile_id"),
        ("document", "profile_id"),
        ("src", "profile_id"),
        ("profile", "id"),
    ] {
        let n = env
            .scalar_i64(&format!("select count(*) from {table} where {col} = '{pid}'"))
            .await?;
        assert_eq!(n, 0, "{table}");
    }
    // the audit log keeps its events (ids only), and gains the purge
    let actions: Vec<String> = sqlx::query_scalar("select action from audit_event where profile_id = $1")
        .bind(pid)
        .fetch_all(env.pool())
        .await?;
    assert!(actions.iter().any(|a| a == "read") && actions.iter().any(|a| a == "purge"));
    assert!(
        !env.rt
            .blobs
            .exists(ownhealth_core::blobs::BlobOwner::Profile(pid), &sha)
    );
    // Sam's data is untouched
    let owner: Uuid = sqlx::query_scalar("select profile_id from observation where id = $1")
        .bind(sams.id)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(owner, env.profile("sam"));
    Ok(())
}

/// A level-3 dedup link (observation_link has no profile_id) and OAuth consents naming the profile,
/// revoked or live, never block the delete; consents drop the profile, and one left empty is revoked.
#[tokio::test]
async fn delete_profile_with_dedup_links_and_oauth_consents() -> R {
    let env = Env::new(true).await?;
    let (lucia, sam, alex) = (env.profile("lucia"), env.profile("sam"), env.user("alex"));
    let mut c = env.pool().acquire().await?;
    let manual = || SrcRef::New(SrcIn::manual(Some(alex)));
    let first = commit_observation(
        &mut c,
        &obs(lucia, "97", "2026-10-02")?,
        &manual(),
        CommitOptions::new("person"),
    )
    .await?;
    let second = commit_observation(
        &mut c,
        &obs(lucia, "98", "2026-10-03")?,
        &manual(),
        CommitOptions::new("person"),
    )
    .await?;
    ownhealth_core::dedup::link_observation(&mut c, first.id, &second.src_id, None).await?;
    sqlx::query(
        "insert into oauth_client (client_id, redirect_uris, document, expires_at) values \
         ('https://claude.example/c.json', '{https://claude.example/cb}', '{}', now())",
    )
    .execute(&mut *c)
    .await?;
    let consent = |profiles: Vec<Uuid>, revoked: bool| {
        sqlx::query_scalar::<_, Uuid>(
            "insert into oauth_consent (user_id, client_id, scopes, profile_ids, default_profile, expires_at, \
             revoked_at) values ($1, 'https://claude.example/c.json', '{read:summary}', $2, $2[1], \
             now() + interval '1 day', case when $3 then now() end) returning id",
        )
        .bind(alex)
        .bind(profiles)
        .bind(revoked)
    };
    let revoked = consent(vec![lucia], true).fetch_one(&mut *c).await?;
    let both = consent(vec![lucia, sam], false).fetch_one(&mut *c).await?;
    let only = consent(vec![lucia], false).fetch_one(&mut *c).await?;
    sqlx::query("insert into oauth_refresh_token (consent_id, secret_sha256, expires_at) values ($1, '\\x01', now() + interval '1 day')")
        .bind(only)
        .execute(&mut *c)
        .await?;
    drop(c);
    let r = env
        .as_user(alex)
        .await?
        .delete("/api/profiles/lucia?confirm=lucia")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(env.scalar_i64("select count(*) from observation_link").await?, 0);
    type Row = (Vec<Uuid>, Option<Uuid>, bool);
    let row = |id: Uuid| {
        sqlx::query_as::<_, Row>(
            "select profile_ids, default_profile, revoked_at is not null from oauth_consent where id = $1",
        )
        .bind(id)
    };
    assert_eq!(row(revoked).fetch_one(env.pool()).await?, (vec![], None, true));
    assert_eq!(row(both).fetch_one(env.pool()).await?, (vec![sam], Some(sam), false));
    assert_eq!(row(only).fetch_one(env.pool()).await?, (vec![], None, true));
    let live_refresh = env
        .scalar_i64(&format!(
            "select count(*) from oauth_refresh_token where consent_id = '{only}' and revoked_at is null"
        ))
        .await?;
    assert_eq!(live_refresh, 0);
    Ok(())
}

#[tokio::test]
async fn shared_blob_survives() -> R {
    let env = Env::new(true).await?;
    let sha = seed(&env, "lucia", Some("24")).await?;
    let again = seed(&env, "sam", Some("24")).await?; // same bytes, other profile
    assert_eq!(sha, again);
    let r = env
        .as_user(env.user("alex"))
        .await?
        .delete("/api/profiles/lucia?confirm=lucia")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert!(
        env.rt
            .blobs
            .exists(ownhealth_core::blobs::BlobOwner::Profile(env.profile("sam")), &sha)
    );
    Ok(())
}

#[tokio::test]
async fn delete_account() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    assert_eq!(
        sam.delete("/api/account?confirm=Sam").await?.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Sam is the only one on sam: closing the login would strand it
    let r = sam.delete("/api/account?confirm=Sam%20Rivera").await?;
    assert_eq!(
        (r.status, &r.json["detail"]["profiles"]),
        (StatusCode::CONFLICT, &json!(["sam"]))
    );
    let r = sam
        .delete("/api/account?confirm=Sam%20Rivera&delete_profile=true")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.json["profile_deleted"]["deleted"], "sam");
    assert!(r.set_cookies()[0].starts_with("oh_session=\"\""));
    assert_eq!(
        sam.get("/api/household").await?.status,
        StatusCode::UNAUTHORIZED,
        "the session is gone"
    );
    let (name, disabled): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("select display_name, disabled_at from app_user where id = $1")
            .bind(env.user("sam"))
            .fetch_one(env.pool())
            .await?;
    assert!(name == "Deleted user" && disabled.is_some());
    let sam_id = env.user("sam");
    assert_eq!(
        env.scalar_i64(&format!(
            "select count(*) from profile_grant where user_id = '{sam_id}'"
        ))
        .await?,
        0
    );
    assert_eq!(
        env.scalar_i64(&format!(
            "select count(*) from profile where id = '{}'",
            env.profile("sam")
        ))
        .await?,
        0
    );
    // Lucía still has Alex as guardian
    let profiles = env.as_user(env.user("alex")).await?.get("/api/household").await?.json["profiles"].clone();
    assert!(profiles.as_array().into_iter().flatten().any(|p| p["slug"] == "lucia"));
    Ok(())
}

/// A proposal names the token that sent it. The login closes all the same, the proposals stay in the
/// review history, and their token stays revoked and unnamed until the profile goes.
#[tokio::test]
async fn delete_account_keeps_the_proposals_its_tokens_sent() -> R {
    let env = Env::new(true).await?;
    let lucia = env.profile("lucia");
    let marta = {
        let mut c = env.pool().acquire().await?;
        ownhealth_core::access::create_user(&mut c, env.fam().household_id, "Marta Rivera", "es", None).await?
    };
    for name in ["sender", "unused"] {
        sqlx::query(
            "insert into api_token (user_id, label, prefix, secret_sha256, scopes, profile_ids, expires_at) \
             values ($1, $2, 'oh_pat_' || $2, sha256(convert_to($2, 'UTF8')), '{read:summary}', array[$3], \
             now() + interval '1 day')",
        )
        .bind(marta)
        .bind(name)
        .bind(lucia)
        .execute(env.pool())
        .await?;
    }
    for status in ["open", "accepted", "rejected"] {
        sqlx::query(
            "insert into review_item (household_id, profile_id, kind, payload, status, proposed_by_token) \
             select $1, $2, 'agent_proposal', '{}', $3, id from api_token where label = 'sender'",
        )
        .bind(env.fam().household_id)
        .bind(lucia)
        .bind(status)
        .execute(env.pool())
        .await?;
    }
    let r = env
        .as_user(marta)
        .await?
        .delete("/api/account?confirm=Marta%20Rivera")
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let tokens: Vec<(String, String, bool)> =
        sqlx::query_as("select prefix, label, revoked_at is not null from api_token where user_id = $1")
            .bind(marta)
            .fetch_all(env.pool())
            .await?;
    assert_eq!(tokens, [("oh_pat_sender".into(), "Deleted user".into(), true)]);
    let kept: Vec<String> = sqlx::query_scalar(
        "select i.status from review_item i join api_token t on t.id = i.proposed_by_token \
         where t.user_id = $1 order by i.status",
    )
    .bind(marta)
    .fetch_all(env.pool())
    .await?;
    assert_eq!(kept, ["accepted", "open", "rejected"]);
    let mut tx = env.pool().begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, lucia).await?;
    tx.commit().await?;
    let left: i64 = sqlx::query_scalar("select count(*) from api_token where user_id = $1")
        .bind(marta)
        .fetch_one(env.pool())
        .await?;
    assert_eq!(left, 0, "the token goes with the last profile it names");
    Ok(())
}

#[tokio::test]
async fn delete_account_checks_before_deleting() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let r = sam
        .post(
            "/api/household/profiles",
            &json!({"display_name": "Mateo Rivera", "role": "guardian"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = sam
        .delete("/api/account?confirm=Sam%20Rivera&delete_profile=true")
        .await?;
    assert_eq!(
        (r.status, &r.json["detail"]["profiles"]),
        (StatusCode::CONFLICT, &json!(["mateo"]))
    );
    assert_eq!(
        env.scalar_i64(&format!(
            "select count(*) from profile where id = '{}'",
            env.profile("sam")
        ))
        .await?,
        1
    );
    Ok(())
}

/// Wait until a statement of another session waits for a lock on `table`; returns that moment.
async fn blocked_on(pool: &sqlx::PgPool, table: &str) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let (waiting, at): (bool, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
            "select exists (select 1 from pg_locks where relation = cast($1 as regclass) and not granted), \
             clock_timestamp()",
        )
        .bind(table)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(at);
        }
        anyhow::ensure!(std::time::Instant::now() < deadline, "no statement waited for {table}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The zip is read from one snapshot, but its audit row is written after the read, in a READ
/// COMMITTED transaction of its own (the audit chain links rows only from one). The row must still
/// carry the time the read began: here the read stalls on a lock while a new value for Alex is saved,
/// and the zip, which leaves that value out, must not be logged as later than it.
#[tokio::test]
async fn the_export_audit_row_carries_the_time_the_read_began() -> R {
    let env = Env::new(true).await?;
    seed(&env, "alex", None).await?;
    let pool = env.pool().clone();
    let mut alex = env.as_user(env.user("alex")).await?;
    let sent_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select clock_timestamp()").fetch_one(&pool).await?;
    let mut lock = pool.begin().await?;
    // the last table of the record the export reads; saving the new value never touches it
    sqlx::query("lock table family_member_document in access exclusive mode")
        .execute(&mut *lock)
        .await?;
    let meanwhile = async {
        let stalled_at = blocked_on(&pool, "family_member_document").await?;
        // a new LDL value for Alex, saved with its audit row while the export waits
        let mut tx = pool.begin().await?;
        let src = SrcRef::New(SrcIn::manual(Some(env.user("alex"))));
        commit_observation(
            &mut tx,
            &obs(env.profile("alex"), "177", "2019-03-07")?,
            &src,
            CommitOptions::new("person"),
        )
        .await?;
        let mut e = AuditEvent::new("user", "ui", "write");
        e.profile_id = Some(env.profile("alex"));
        write_audit(&mut tx, &e).await?;
        let saved_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
        tx.commit().await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        lock.rollback().await?;
        anyhow::Ok((stalled_at, saved_at))
    };
    let zip = json!({"fmt": "zip"});
    let (asked, held) = tokio::join!(alex.post("/api/profiles/alex/export", &zip), meanwhile);
    let (stalled_at, saved_at) = held?;
    let r = asked?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let z = unzip(&r.bytes)?;
    let observations =
        String::from_utf8_lossy(z.get("fhir/Observation.ndjson").map_or(&[][..], Vec::as_slice)).to_string();
    // the new value is the only one dated 2019-03-07
    assert!(
        !observations.contains("2019-03-07"),
        "the zip holds the state from when the export began"
    );
    let manifest: Value = serde_json::from_slice(z.get("export-manifest.json").map_or(&[][..], Vec::as_slice))?;
    let generated_at = chrono::DateTime::parse_from_rfc3339(manifest["generated_at"].as_str().unwrap_or_default())?;
    let at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select ts from audit_event where action = 'export' and profile_id = $1")
            .bind(env.profile("alex"))
            .fetch_one(&pool)
            .await?;
    assert!(
        sent_at <= at && at < stalled_at && at < saved_at && at <= generated_at,
        "stamped at the read: {sent_at} <= {at} < {stalled_at} (stall), {saved_at} (new value), <= {generated_at} (manifest)"
    );
    Ok(())
}
