//! `GET /sources/{src_id}/printed`: what is printed on file behind a citation, what became of it, and
//! one answer for every source the caller cannot open. Made-up values only.

mod lane_i;

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app, lab_document, manual_src, obs};
use ownhealth_core::archive::{RecordKind, link};
use ownhealth_core::citation_state::{SourceState, source_states};
use ownhealth_core::observations::{
    CommitOptions, Committed, EffectivePrecision, commit_observation, retract_observation, supersede_observation,
    supersede_observation_with_options,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const TOOL: &str = "GET /api/sources/{src_id}/printed";

async fn add(a: &App, who: &str, value: &str, extra: Value) -> anyhow::Result<Committed> {
    let mut c = a.conn().await?;
    let row = obs(a.family.profile(who), value, extra);
    Ok(commit_observation(&mut c, &row, &manual_src().into(), CommitOptions::new("person")).await?)
}

async fn correct(a: &App, old: Uuid, value: &str, extra: Value, src: SrcRef) -> anyhow::Result<Committed> {
    let mut c = a.conn().await?;
    let row = obs(a.family.profile("alex"), value, extra);
    Ok(supersede_observation(&mut c, old, &row, &src, "person", "typing error", None).await?)
}

async fn withdraw(a: &App, id: Uuid) -> R {
    let mut c = a.conn().await?;
    retract_observation(&mut c, id, "entered in error").await?;
    Ok(())
}

async fn grant(a: &App, who: &str, profile: &str, categories: &[&str]) -> R {
    let done = sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user(who))
        .bind(a.family.profile(profile))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(done.rows_affected(), 1, "{who} on {profile}");
    Ok(())
}

/// The status, the content type and the exact bytes of the answer.
async fn raw(a: &App, who: &str, src_id: &str) -> anyhow::Result<(StatusCode, String, Vec<u8>)> {
    let req = Request::get(format!("/sources/{src_id}/printed"))
        .header(header::COOKIE, a.cookie(who).await?)
        .body(Body::empty())?;
    let (status, headers, body) = a.send_raw(req).await?;
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    Ok((status, kind, body))
}

async fn printed(a: &App, who: &str, src_id: &str) -> anyhow::Result<Value> {
    let (status, _, body) = raw(a, who, src_id).await?;
    let v: Value = serde_json::from_slice(&body)?;
    assert_eq!(status, StatusCode::OK, "{who} {src_id}: {v}");
    Ok(v)
}

/// The LDL of [`obs`] as the route writes it.
fn ldl(value: &str) -> Value {
    json!({"name": "Colesterol LDL", "value": value, "unit": "mg/dL", "date": "2026-09-14",
           "date_precision": "unspecified", "at": null})
}

/// The only printed result, with what became of it.
fn was(value: &str, state: &str) -> Value {
    let mut v = ldl(value);
    v["state"] = json!(state);
    v
}

/// The version in use now of the only printed result.
fn in_use(value: &str, src_id: &str) -> Value {
    let mut v = ldl(value);
    v["src_id"] = json!(src_id);
    v["replaces"] = json!(0);
    v
}

#[tokio::test]
async fn the_printed_value_comes_as_printed_with_the_precision_of_its_date() -> R {
    let a = app().await?;
    let plain = add(
        &a,
        "alex",
        "97.5",
        json!({"printed_value": "< 97,50", "printed_unit": "mg/dl"}),
    )
    .await?;
    let v = printed(&a, "alex", &plain.src_id).await?;
    let mut row = was("< 97,50", "unchanged");
    row["unit"] = json!("mg/dl");
    assert_eq!(v, json!({"state": "unchanged", "printed": [row], "in_use": []}));

    // half past midnight in Madrid is the day before in UTC: the date is the one that was entered
    let night = json!({"effective_at": "2026-09-14T00:30:00+02:00"});
    for (precision, name, at) in [
        (EffectivePrecision::Date, "date", Value::Null),
        (EffectivePrecision::Exact, "exact", json!("2026-09-14T00:30:00+02:00")),
    ] {
        let mut c = a.conn().await?;
        let row = obs(a.family.profile("alex"), "97", night.clone());
        let options = CommitOptions {
            effective_precision: precision,
            ..CommitOptions::new("person")
        };
        let done = commit_observation(&mut c, &row, &manual_src().into(), options).await?;
        drop(c);
        let v = printed(&a, "alex", &done.src_id).await?;
        assert_eq!(v["printed"][0]["date"], "2026-09-14", "{v}");
        assert_eq!(v["printed"][0]["date_precision"], name, "{v}");
        assert_eq!(v["printed"][0]["at"], at, "{v}");
    }
    Ok(())
}

#[tokio::test]
async fn a_corrected_value_keeps_its_print_and_names_the_one_in_use() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let second = correct(&a, first.id, "98", json!({}), manual_src().into()).await?;
    let third = correct(&a, second.id, "99", json!({}), manual_src().into()).await?;
    for (src, value) in [(&first.src_id, "97"), (&second.src_id, "98")] {
        assert_eq!(
            printed(&a, "alex", src).await?,
            json!({"state": "corrected", "printed": [was(value, "corrected")], "in_use": [in_use("99", &third.src_id)]})
        );
    }
    assert_eq!(
        printed(&a, "alex", &third.src_id).await?,
        json!({"state": "unchanged", "printed": [was("99", "unchanged")], "in_use": []})
    );

    // a version that keeps the source is the value the source stands for, printed once
    let kept = add(&a, "alex", "50", json!({})).await?;
    let same = SrcRef::Id(kept.src_id.clone());
    correct(&a, kept.id, "51", json!({}), same).await?;
    assert_eq!(
        printed(&a, "alex", &kept.src_id).await?,
        json!({"state": "unchanged", "printed": [was("51", "unchanged")], "in_use": []})
    );
    Ok(())
}

/// Three versions of one result of Alex: the last one has the source of the first again, and the one between them is in a
/// category that a reader of labs may not open.
async fn there_and_back(a: &App, values: [&str; 3]) -> anyhow::Result<[Committed; 3]> {
    let first = add(a, "alex", values[0], json!({})).await?;
    let other = json!({"category": "vital-signs"});
    let second = correct(a, first.id, values[1], other, manual_src().into()).await?;
    let same = SrcRef::Id(first.src_id.clone());
    let third = correct(a, second.id, values[2], json!({}), same).await?;
    Ok([first, second, third])
}

/// Only the last version that a source stands behind is printed, also when another source came between. The answer never
/// tells of the version between, so it is the same for a reader who may not open that one.
#[tokio::test]
async fn a_value_that_returns_to_its_source_is_printed_once() -> R {
    let a = app().await?;
    grant(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    let [first, second, third] = there_and_back(&a, ["97", "98", "99"]).await?;
    assert_eq!(third.src_id, first.src_id);
    // control: the version between is closed to Sam and open to Alex, who is told what came after it
    assert_eq!(raw(&a, "sam", &second.src_id).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(
        printed(&a, "alex", &second.src_id).await?,
        json!({"state": "corrected", "printed": [was("98", "corrected")], "in_use": [in_use("99", &first.src_id)]})
    );

    // the last version was withdrawn: so was the value of this source
    let [gone, _, last] = there_and_back(&a, ["57", "58", "59"]).await?;
    withdraw(&a, last.id).await?;
    for who in ["alex", "sam"] {
        for (src, value, state) in [(&first.src_id, "99", "unchanged"), (&gone.src_id, "59", "withdrawn")] {
            assert_eq!(
                printed(&a, who, src).await?,
                json!({"state": state, "printed": [was(value, state)], "in_use": []}),
                "{who}"
            );
        }
    }
    // the audit does not name the version between either
    assert_eq!(
        audited(&a, "sam").await?,
        [vec![first.src_id.clone()], vec![gone.src_id]]
    );

    // a later correction with a source of its own: still one printed value, and one in use
    let fourth = correct(&a, third.id, "100", json!({}), manual_src().into()).await?;
    for who in ["alex", "sam"] {
        assert_eq!(
            printed(&a, who, &first.src_id).await?,
            json!({"state": "corrected", "printed": [was("99", "corrected")], "in_use": [in_use("100", &fourth.src_id)]}),
            "{who}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_withdrawn_value_keeps_its_print_and_says_so() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let second = correct(&a, first.id, "98", json!({}), manual_src().into()).await?;
    assert_eq!(printed(&a, "alex", &first.src_id).await?["state"], "corrected");
    withdraw(&a, second.id).await?;
    for (src, value) in [(&first.src_id, "97"), (&second.src_id, "98")] {
        assert_eq!(
            printed(&a, "alex", src).await?,
            json!({"state": "withdrawn", "printed": [was(value, "withdrawn")], "in_use": []})
        );
    }
    Ok(())
}

/// A version that still waits for review replaced nothing yet, after the first value and after a correction.
#[tokio::test]
async fn a_newer_version_that_waits_for_review_is_no_correction() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let one = add(&a, "alex", "50", json!({})).await?;
    let two = correct(&a, one.id, "51", json!({}), manual_src().into()).await?;
    for (old, value) in [(first.id, "98"), (two.id, "52")] {
        let mut c = a.conn().await?;
        let row = obs(a.family.profile("alex"), value, json!({}));
        let options = CommitOptions {
            status: "provisional",
            supersedes: Some(old),
            ..CommitOptions::new("person")
        };
        commit_observation(&mut c, &row, &manual_src().into(), options).await?;
    }
    for (src, value) in [(&first.src_id, "97"), (&two.src_id, "51")] {
        assert_eq!(
            printed(&a, "alex", src).await?,
            json!({"state": "unchanged", "printed": [was(value, "unchanged")], "in_use": []})
        );
    }
    // control: a correction in use is told, and it stays the one in use
    assert_eq!(
        printed(&a, "alex", &one.src_id).await?,
        json!({"state": "corrected", "printed": [was("50", "corrected")], "in_use": [in_use("51", &two.src_id)]})
    );
    Ok(())
}

/// A diagnosis behind the source `src_id`, in the state `status`.
async fn diagnosis(a: &App, src_id: &str, status: &str, supersedes: Option<Uuid>) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into condition (profile_id, text, clinical_status, src_id, status, status_reason, supersedes, fhir)
         values ($1, 'Synthetic diagnosis', 'active', $2, $3, 'Synthetic reason', $4, '{}'::jsonb) returning id",
    )
    .bind(a.family.profile("alex"))
    .bind(src_id)
    .bind(status)
    .bind(supersedes)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// The state is that of the printed value, whatever became of a diagnosis with the same source.
#[tokio::test]
async fn another_record_behind_the_source_does_not_change_the_state_of_the_value() -> R {
    let a = app().await?;
    let (one, two) = (
        add(&a, "alex", "97", json!({})).await?,
        add(&a, "alex", "50", json!({})).await?,
    );
    let old = diagnosis(&a, &one.src_id, "superseded", None).await?;
    let mut c = a.conn().await?;
    let new_src = create_src(&mut c, &manual_src()).await?;
    diagnosis(&a, &new_src, "current", Some(old)).await?;
    diagnosis(&a, &two.src_id, "retracted", None).await?;

    // control: both diagnoses did change, and the state of the whole source says so
    let states = source_states(&mut c, &[&one.src_id, &two.src_id]).await?;
    drop(c);
    assert_eq!(states[&one.src_id], SourceState::Corrected { by: vec![new_src] });
    assert_eq!(states[&two.src_id], SourceState::Withdrawn { by: vec![] });
    for (src, value) in [(&one.src_id, "97"), (&two.src_id, "50")] {
        assert_eq!(
            printed(&a, "alex", src).await?,
            json!({"state": "unchanged", "printed": [was(value, "unchanged")], "in_use": []})
        );
    }

    // control: a change of the value itself is told, beside the changed diagnosis
    let newer = correct(&a, one.id, "98", json!({}), manual_src().into()).await?;
    assert_eq!(
        printed(&a, "alex", &one.src_id).await?,
        json!({"state": "corrected", "printed": [was("97", "corrected")], "in_use": [in_use("98", &newer.src_id)]})
    );
    withdraw(&a, newer.id).await?;
    withdraw(&a, two.id).await?;
    for src in [&one.src_id, &two.src_id] {
        assert_eq!(printed(&a, "alex", src).await?["state"], "withdrawn");
    }
    Ok(())
}

/// The sources each read of `who` names in the audit, oldest first.
async fn audited(a: &App, who: &str) -> anyhow::Result<Vec<Vec<String>>> {
    Ok(
        sqlx::query_scalar("select src_ids from audit_event where tool = $1 and actor_id = $2 order by id")
            .bind(TOOL)
            .bind(a.family.user(who))
            .fetch_all(&a.rt.pool)
            .await?,
    )
}

/// A sensitive newer version closes the versions before it. For a reader without sensitive records the
/// source is then as unknown as one that never existed, also after that version is withdrawn.
#[tokio::test]
async fn a_sensitive_newer_version_closes_the_source_before_it() -> R {
    let a = app().await?;
    grant(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    // control: Sam opens the value until the sensitive version replaces it
    assert_eq!(printed(&a, "sam", &first.src_id).await?["state"], "unchanged");
    let unknown = raw(&a, "sam", "src_neverexisted").await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);

    let private = json!({"sensitivity": ["sexual_health"]});
    let second = correct(&a, first.id, "98", private, manual_src().into()).await?;
    for src in [&first.src_id, &second.src_id] {
        assert_eq!(raw(&a, "sam", src).await?, unknown, "{src}");
    }
    let owner = printed(&a, "alex", &first.src_id).await?;
    assert_eq!(owner["in_use"], json!([in_use("98", &second.src_id)]));

    withdraw(&a, second.id).await?;
    for src in [&first.src_id, &second.src_id] {
        assert_eq!(raw(&a, "sam", src).await?, unknown, "withdrawn: {src}");
    }
    assert_eq!(printed(&a, "alex", &first.src_id).await?["state"], "withdrawn");

    // the one read that Sam was shown, and no line for a refusal
    assert_eq!(audited(&a, "sam").await?, [vec![first.src_id]]);
    Ok(())
}

/// A correction can put a result in another category, whose scope the reader does not hold. That closes
/// the newer version alone: the reader sees that the value was corrected, never by what, and nothing
/// changes for that reader when the hidden version is withdrawn.
#[tokio::test]
async fn a_hidden_newer_version_and_its_withdrawal_stay_hidden() -> R {
    let a = app().await?;
    grant(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let body = json!({"name": "Colesterol LDL", "value": "98", "unit": "mg/dL", "date": "2026-09-14",
                      "category": "vital-signs", "corrects": first.id, "reason": "wrong category"});
    let (s, second) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    let second_id: Uuid = second["id"].as_str().unwrap_or_default().parse()?;
    let second_src = second["src"].as_str().unwrap_or_default();
    let unknown = raw(&a, "sam", "src_neverexisted").await?;
    assert_eq!(raw(&a, "sam", second_src).await?, unknown);

    let before = raw(&a, "sam", &first.src_id).await?;
    let v: Value = serde_json::from_slice(&before.2)?;
    assert_eq!(before.0, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({"state": "corrected", "printed": [was("97", "corrected")], "in_use": []})
    );
    let owner = printed(&a, "alex", &first.src_id).await?;
    assert_eq!(owner["in_use"][0]["src_id"], json!(second_src), "{owner}");
    assert_eq!(owner["in_use"][0]["value"], "98", "{owner}");

    withdraw(&a, second_id).await?;
    assert_eq!(raw(&a, "sam", &first.src_id).await?, before);
    // the owner does see the withdrawal
    assert_eq!(printed(&a, "alex", &first.src_id).await?["state"], "withdrawn");

    // the audit of Sam's reads names the cited source alone
    assert_eq!(
        audited(&a, "sam").await?,
        [vec![first.src_id.clone()], vec![first.src_id]]
    );
    Ok(())
}

#[tokio::test]
async fn a_source_with_no_printed_value_has_nothing_to_compare() -> R {
    let a = app().await?;
    let mut c = a.conn().await?;
    let (document, _) = lab_document(&mut c, &a, "alex").await?;
    let page = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(a.family.profile("alex")),
            document_id: Some(document),
            page_no: Some(1),
            bbox: Some([10.0, 20.0, 30.0, 40.0]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    drop(c);
    let (s, note) = a
        .post(
            "alex",
            "/profiles/alex/notes",
            Some(json!({"kind": "note", "body": "Synthetic note"})),
        )
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{note}");
    let note: String = sqlx::query_scalar("select src_id from note where id = $1::uuid")
        .bind(note["id"].as_str())
        .fetch_one(&a.rt.pool)
        .await?;
    for src in [page, note] {
        assert_eq!(
            printed(&a, "alex", &src).await?,
            json!({"state": null, "printed": [], "in_use": []}),
            "{src}"
        );
    }
    Ok(())
}

/// Each hidden source beside somebody who opens it, so no case can pass because nothing is there.
#[tokio::test]
async fn every_unavailable_source_gets_the_same_bytes() -> R {
    let a = app().await?;
    let unknown = raw(&a, "sam", "src_neverexisted").await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert_eq!(
        serde_json::from_slice::<Value>(&unknown.2)?,
        json!({"detail": {"code": "unknown", "message": "Unknown source."}})
    );
    for id in [
        "97",
        "src_",
        "src_UPPER",
        "src_a%20b",
        "src_a%2Fb",
        "src_%00",
        "src_%FF",
    ] {
        assert_eq!(raw(&a, "sam", id).await?, unknown, "badly formed: {id}");
    }

    // a missing scope: Sam reads only the summary of Alex
    let lab = add(&a, "alex", "97", json!({})).await?.src_id;
    assert_eq!(raw(&a, "sam", &lab).await?, unknown);
    assert_eq!(printed(&a, "alex", &lab).await?["printed"][0]["value"], "97");
    grant(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    assert_eq!(printed(&a, "sam", &lab).await?["printed"][0]["value"], "97");

    // a sensitive record: now Sam reads labs, and this one is still out of reach
    let private = add(&a, "alex", "12", json!({"sensitivity": ["mental_health"]})).await?;
    assert_eq!(raw(&a, "sam", &private.src_id).await?, unknown);
    assert_eq!(printed(&a, "alex", &private.src_id).await?["printed"][0]["value"], "12");

    // another profile: Sam has no grant on Carmen, Alex cares for her
    let other = add(&a, "carmen", "101", json!({})).await?.src_id;
    assert_eq!(raw(&a, "sam", &other).await?, unknown);
    assert_eq!(printed(&a, "alex", &other).await?["printed"][0]["value"], "101");

    // a genome finding: readable for Alex, with no printed value
    let mut c = a.conn().await?;
    let genome = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(a.family.profile("alex")),
            import_ref: Some("synthetic-genome-v1.json".into()),
            ..SrcIn::new("genome_facts")
        },
    )
    .await?;
    drop(c);
    assert_eq!(raw(&a, "sam", &genome).await?, unknown);
    assert_eq!(printed(&a, "alex", &genome).await?["printed"], json!([]));

    // a refusal writes no read of a source it did not show
    let sams: i64 = sqlx::query_scalar("select count(*) from audit_event where tool = $1 and actor_id = $2")
        .bind(TOOL)
        .bind(a.family.user("sam"))
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(sams, 1, "only the one lab Sam opened");
    Ok(())
}

#[tokio::test]
async fn a_read_is_audited_with_the_sources_it_showed_and_nothing_else() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let second = correct(&a, first.id, "98", json!({}), manual_src().into()).await?;
    printed(&a, "alex", &first.src_id).await?;
    type Row = (String, Option<Uuid>, Vec<String>, Option<String>);
    let rows: Vec<Row> =
        sqlx::query_as("select action, profile_id, src_ids, args_summary from audit_event where tool = $1")
            .bind(TOOL)
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(
        rows,
        [(
            "read".to_string(),
            Some(a.family.profile("alex")),
            vec![first.src_id, second.src_id],
            None
        )]
    );
    Ok(())
}

/// One new source behind the results `values` of Alex, each on a day of its own: the source and the results.
async fn shared_source(a: &App, values: &[(&str, &str)]) -> anyhow::Result<(String, Vec<Uuid>)> {
    let mut c = a.conn().await?;
    let src = create_src(&mut c, &manual_src()).await?;
    let mut ids = Vec::new();
    for (value, day) in values {
        let row = obs(a.family.profile("alex"), value, json!({"day": day}));
        let shared = SrcRef::Id(src.clone());
        ids.push(
            commit_observation(&mut c, &row, &shared, CommitOptions::new("person"))
                .await?
                .id,
        );
    }
    Ok((src, ids))
}

/// The state of each printed result, by its value. No test here depends on the order of the answer: two results can be
/// recorded at the same moment.
fn states(v: &Value) -> BTreeMap<&str, &str> {
    let printed = v["printed"].as_array().into_iter().flatten();
    printed
        .filter_map(|r| Some((r["value"].as_str()?, r["state"].as_str()?)))
        .collect()
}

/// The printed value that each version in use came after, by the source of that version.
fn came_after(v: &Value) -> BTreeMap<&str, &str> {
    let in_use = v["in_use"].as_array().into_iter().flatten();
    let value = |r: &Value| v["printed"][usize::try_from(r["replaces"].as_u64()?).ok()?]["value"].as_str();
    in_use
        .filter_map(|r| Some((r["src_id"].as_str()?, value(r)?)))
        .collect()
}

/// A source can stand behind several results. Each one has its own state, and each version in use names the result
/// that it came after.
#[tokio::test]
async fn each_result_behind_one_source_has_its_own_state() -> R {
    let a = app().await?;
    let days = [
        ("97", "2026-09-14"),
        ("50", "2026-10-14"),
        ("60", "2026-11-14"),
        ("70", "2026-12-14"),
    ];
    let (src, ids) = shared_source(&a, &days).await?;
    let v = printed(&a, "alex", &src).await?;
    assert_eq!(
        states(&v),
        BTreeMap::from(days.map(|(value, _)| (value, "unchanged"))),
        "{v}"
    );

    let third = correct(&a, ids[2], "61", json!({"day": "2026-11-14"}), manual_src().into()).await?;
    withdraw(&a, ids[1]).await?;
    let gone = correct(&a, ids[3], "71", json!({"day": "2026-12-14"}), manual_src().into()).await?;
    withdraw(&a, gone.id).await?;
    let v = printed(&a, "alex", &src).await?;
    let want = [
        ("97", "unchanged"),
        ("50", "withdrawn"),
        ("60", "corrected"),
        ("70", "withdrawn"),
    ];
    assert_eq!(states(&v), BTreeMap::from(want), "{v}");
    assert_eq!(v["state"], "corrected", "the source as a whole: {v}");
    assert_eq!(came_after(&v), BTreeMap::from([(third.src_id.as_str(), "60")]), "{v}");

    // two results in use now
    let first = correct(&a, ids[0], "98", json!({}), manual_src().into()).await?;
    let v = printed(&a, "alex", &src).await?;
    let want = [(third.src_id.as_str(), "60"), (first.src_id.as_str(), "97")];
    assert_eq!(came_after(&v), BTreeMap::from(want), "{v}");
    Ok(())
}

/// A newer version that the reader may not open is told as a correction of its own result alone, and its withdrawal
/// changes nothing for that reader, beside another result that did change.
#[tokio::test]
async fn a_hidden_newer_version_of_one_result_stays_hidden_beside_another() -> R {
    let a = app().await?;
    grant(&a, "sam", "alex", &["read:summary", "read:labs"]).await?;
    let (src, ids) = shared_source(&a, &[("97", "2026-09-14"), ("50", "2026-10-14")]).await?;
    let hidden = correct(
        &a,
        ids[0],
        "98",
        json!({"category": "vital-signs"}),
        manual_src().into(),
    )
    .await?;
    withdraw(&a, ids[1]).await?;
    // control: the newer version is closed to Sam and open to Alex
    assert_eq!(raw(&a, "sam", &hidden.src_id).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(raw(&a, "alex", &hidden.src_id).await?.0, StatusCode::OK);

    let before = printed(&a, "sam", &src).await?;
    let want = [("97", "corrected"), ("50", "withdrawn")];
    assert_eq!(states(&before), BTreeMap::from(want), "{before}");
    assert_eq!(before["in_use"], json!([]), "{before}");
    withdraw(&a, hidden.id).await?;
    assert_eq!(printed(&a, "sam", &src).await?, before);
    let owner = printed(&a, "alex", &src).await?;
    let want = [("97", "withdrawn"), ("50", "withdrawn")];
    assert_eq!(states(&owner), BTreeMap::from(want), "{owner}");
    // the audit of Sam's reads names the source alone
    assert_eq!(audited(&a, "sam").await?, [vec![src.clone()], vec![src]]);
    Ok(())
}

/// The state of a result comes from its withdrawn newer version, so the audit names that one, also when another
/// result of the source was corrected.
#[tokio::test]
async fn a_withdrawn_newer_version_that_decides_a_state_is_in_the_audit() -> R {
    let a = app().await?;
    let (src, ids) = shared_source(&a, &[("97", "2026-09-14"), ("50", "2026-10-14")]).await?;
    let gone = correct(&a, ids[0], "98", json!({}), manual_src().into()).await?;
    withdraw(&a, gone.id).await?;
    assert_eq!(printed(&a, "alex", &src).await?["state"], "withdrawn");
    let used = correct(&a, ids[1], "51", json!({}), manual_src().into()).await?;
    assert_eq!(printed(&a, "alex", &src).await?["state"], "corrected");

    assert_eq!(
        audited(&a, "alex").await?,
        [
            vec![src.clone(), gone.src_id.clone()],
            vec![src, used.src_id, gone.src_id]
        ]
    );
    Ok(())
}

/// Page `page` of a file of Alex, as an import of a clinical archive names it.
async fn archive_page(a: &App, page: i32) -> anyhow::Result<SrcIn> {
    let mut c = a.conn().await?;
    let (document, _) = lab_document(&mut c, a, "alex").await?;
    Ok(SrcIn {
        profile_id: Some(a.family.profile("alex")),
        document_id: Some(document),
        page_no: Some(page),
        import_ref: Some(format!("archive:synthetic#L{page}")),
        ..SrcIn::new("document_region")
    })
}

/// A page of a clinical archive that confirms the result `id`: the source of that page.
async fn confirm(a: &App, id: Uuid, page: i32) -> anyhow::Result<String> {
    let source = archive_page(a, page).await?;
    let mut c = a.conn().await?;
    let src = link(&mut c, RecordKind::Observation, id, source).await?;
    src.ok_or_else(|| anyhow::anyhow!("page {page} is cited for this result already"))
}

/// A correction by hand, as the biomarker page sends it.
async fn by_hand(a: &App, old: Uuid, value: &str, category: Option<&str>) -> anyhow::Result<Committed> {
    let body = json!({"name": "Colesterol LDL", "value": value, "unit": "mg/dL", "date": "2026-09-14",
                      "category": category, "corrects": old, "reason": "typing error"});
    let (s, new) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{new}");
    Ok(Committed {
        id: new["id"].as_str().unwrap_or_default().parse()?,
        src_id: new["src"].as_str().unwrap_or_default().to_string(),
    })
}

/// A re-derivation, with the call that `rederive` makes: the new version keeps the source of the old one.
async fn rederived(a: &App, old: &Committed, value: &str) -> anyhow::Result<Committed> {
    correct(a, old.id, value, json!({}), SrcRef::Id(old.src_id.clone())).await
}

/// What Alex is told of a source: each printed value with its state, and each value in use with its source and the
/// index of the printed value that it came after.
async fn told(a: &App, src_id: &str) -> anyhow::Result<Value> {
    let v = printed(a, "alex", src_id).await?;
    let rows = |key: &str| v[key].as_array().cloned().unwrap_or_default();
    let shown: Vec<Value> = rows("printed")
        .iter()
        .map(|r| json!([r["value"], r["state"]]))
        .collect();
    let used: Vec<Value> = rows("in_use")
        .iter()
        .map(|r| json!([r["value"], r["src_id"], r["replaces"]]))
        .collect();
    Ok(json!([v["state"], shown, used]))
}

/// The state of the whole source, as every other reader of a citation asks for it.
async fn state_of(a: &App, src_id: &str) -> anyhow::Result<Option<SourceState>> {
    let mut c = a.conn().await?;
    Ok(source_states(&mut c, &[src_id]).await?.remove(src_id))
}

/// The result was read from the page itself. A correction takes the page over as a link, and the page still printed the
/// first value.
#[tokio::test]
async fn a_page_keeps_its_print_when_its_own_result_is_corrected() -> R {
    let a = app().await?;
    let page = archive_page(&a, 1).await?;
    let row = obs(a.family.profile("alex"), "97", json!({"document_id": page.document_id}));
    let mut c = a.conn().await?;
    let first = commit_observation(&mut c, &row, &page.into(), CommitOptions::new("person")).await?;
    drop(c);
    assert_eq!(
        told(&a, &first.src_id).await?,
        json!(["unchanged", [["97", "unchanged"]], []])
    );
    // the second correction takes the link over from the first one
    let mut last = first.id;
    for value in ["98", "99"] {
        let new = by_hand(&a, last, value, None).await?;
        assert_eq!(
            told(&a, &first.src_id).await?,
            json!(["corrected", [["97", "corrected"]], [[value, new.src_id, 0]]])
        );
        assert_eq!(
            state_of(&a, &first.src_id).await?,
            Some(SourceState::Corrected { by: vec![new.src_id] })
        );
        last = new.id;
    }
    Ok(())
}

/// The same for a page that only confirms a result with a source of its own.
#[tokio::test]
async fn a_page_that_confirms_a_result_keeps_its_print_when_that_is_corrected() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    assert_eq!(told(&a, &page).await?, json!(["unchanged", [["97", "unchanged"]], []]));
    let second = by_hand(&a, first.id, "98", None).await?;
    for src in [&page, &first.src_id] {
        assert_eq!(
            told(&a, src).await?,
            json!(["corrected", [["97", "corrected"]], [["98", second.src_id, 0]]]),
            "{src}"
        );
        assert_eq!(
            state_of(&a, src).await?,
            Some(SourceState::Corrected {
                by: vec![second.src_id.clone()]
            }),
            "{src}"
        );
    }
    Ok(())
}

/// A re-derived version is the same reading, so it takes the place of the one before it on the page too, before a
/// correction and after one.
#[tokio::test]
async fn a_rederived_result_behind_a_page_is_told_once() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    let again = rederived(&a, &first, "97.0").await?;
    assert_eq!(
        told(&a, &page).await?,
        json!(["unchanged", [["97.0", "unchanged"]], []])
    );
    let second = by_hand(&a, again.id, "98", None).await?;
    assert_eq!(
        told(&a, &page).await?,
        json!(["corrected", [["97.0", "corrected"]], [["98", second.src_id, 0]]])
    );
    rederived(&a, &second, "98.0").await?;
    assert_eq!(
        told(&a, &page).await?,
        json!(["corrected", [["97.0", "corrected"]], [["98.0", second.src_id, 0]]])
    );
    Ok(())
}

/// A page that was cited for the corrected value did print that one, whatever another page printed before.
#[tokio::test]
async fn a_page_cited_for_the_corrected_value_keeps_that_value() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let old_page = confirm(&a, first.id, 1).await?;
    let second = by_hand(&a, first.id, "98", None).await?;
    let new_page = confirm(&a, second.id, 2).await?;
    assert_eq!(
        told(&a, &new_page).await?,
        json!(["unchanged", [["98", "unchanged"]], []])
    );
    let third = by_hand(&a, second.id, "99", None).await?;
    for (page, value) in [(old_page, "97"), (new_page, "98")] {
        assert_eq!(
            told(&a, &page).await?,
            json!(["corrected", [[value, "corrected"]], [["99", third.src_id, 0]]])
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_page_says_that_the_corrected_value_was_withdrawn() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    let second = by_hand(&a, first.id, "98", None).await?;
    withdraw(&a, second.id).await?;
    assert_eq!(told(&a, &page).await?, json!(["withdrawn", [["97", "withdrawn"]], []]));
    assert_eq!(
        state_of(&a, &page).await?,
        Some(SourceState::Withdrawn {
            by: vec![second.src_id]
        })
    );
    Ok(())
}

/// An amended report can replace a result with a value that still waits for review. That value takes the links over too.
/// It is not in use yet, and the page did not print it.
#[tokio::test]
async fn a_value_that_waits_for_review_does_not_stand_in_for_the_printed_one() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    let mut c = a.conn().await?;
    let row = obs(a.family.profile("alex"), "98", json!({}));
    let options = CommitOptions {
        status: "provisional",
        ..CommitOptions::new("person")
    };
    let src = manual_src().into();
    let waits = supersede_observation_with_options(&mut c, first.id, &row, &src, "amended report", &options).await?;
    drop(c);
    assert_eq!(told(&a, &page).await?, json!(["corrected", [["97", "corrected"]], []]));
    assert_eq!(state_of(&a, &page).await?, Some(SourceState::Corrected { by: vec![] }));
    // control: a page that is cited for the waiting value itself printed that one
    let other = confirm(&a, waits.id, 2).await?;
    assert_eq!(told(&a, &other).await?, json!(["unchanged", [["98", "unchanged"]], []]));
    Ok(())
}

/// A page is closed to a reader who may not open every result behind it, the corrected one included.
#[tokio::test]
async fn a_page_stays_closed_to_a_reader_who_may_not_open_the_correction() -> R {
    let a = app().await?;
    grant(&a, "sam", "alex", &["read:summary", "read:labs", "read:records"]).await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    // control: Sam opens the page until the correction puts the result in a category that Sam may not read
    assert_eq!(
        printed(&a, "sam", &page).await?,
        json!({"state": "unchanged", "printed": [was("97", "unchanged")], "in_use": []})
    );
    let second = by_hand(&a, first.id, "98", Some("vital-signs")).await?;
    let unknown = raw(&a, "sam", "src_neverexisted").await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert_eq!(raw(&a, "sam", &page).await?, unknown);
    assert_eq!(
        told(&a, &page).await?,
        json!(["corrected", [["97", "corrected"]], [["98", second.src_id, 0]]])
    );
    withdraw(&a, second.id).await?;
    assert_eq!(raw(&a, "sam", &page).await?, unknown);
    // the one read that Sam was shown
    assert_eq!(audited(&a, "sam").await?, [vec![page]]);
    Ok(())
}

/// The state of the source says what the answer about its printed value says, when the result that the page confirms is
/// derived again before a correction and after one.
#[tokio::test]
async fn the_state_of_a_page_agrees_with_its_print_when_the_result_is_rederived() -> R {
    let a = app().await?;
    let first = add(&a, "alex", "97", json!({})).await?;
    let page = confirm(&a, first.id, 1).await?;
    let again = rederived(&a, &first, "97.0").await?;
    for src in [&page, &first.src_id] {
        assert_eq!(told(&a, src).await?[0], "unchanged", "{src}");
        assert_eq!(state_of(&a, src).await?, Some(SourceState::Unchanged), "{src}");
    }

    let second = by_hand(&a, again.id, "98", None).await?;
    let last = rederived(&a, &second, "98.0").await?;
    let by = vec![second.src_id];
    assert_eq!(told(&a, &page).await?[0], "corrected");
    assert_eq!(
        state_of(&a, &page).await?,
        Some(SourceState::Corrected { by: by.clone() })
    );

    withdraw(&a, last.id).await?;
    assert_eq!(told(&a, &page).await?[0], "withdrawn");
    assert_eq!(state_of(&a, &page).await?, Some(SourceState::Withdrawn { by }));
    Ok(())
}
