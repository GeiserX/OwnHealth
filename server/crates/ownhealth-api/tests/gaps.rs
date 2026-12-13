//! `GET /api/profiles/{p}/gaps` and `GET /api/profiles/{p}/gaps/{key}/letter.pdf`: a visit typed by
//! hand with no report on file is a gap with its words and src, its letter prints for a country that
//! has one, the download is audited without the name or the provider, and nothing in the request or
//! the schema holds an identity number.

mod lane_i;

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use serde_json::{Value, json};

async fn visit(a: &App) -> anyhow::Result<String> {
    visit_of(a, "alex").await
}

/// A visit typed by hand for one profile, and the key of its gap.
async fn visit_of(a: &App, slug: &str) -> anyhow::Result<String> {
    let body = json!({"period_start": "2025-11-10T09:30:00Z", "reason_text": "Right knee pain",
                      "provider_name": "Traumatología · Hospital Norte"});
    let (s, v) = a
        .post("alex", &format!("/profiles/{slug}/records/visit"), Some(body))
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, doc) = a
        .get("alex", &format!("/profiles/{slug}/gaps?lang=es&as_of=2026-11-07"))
        .await?;
    assert_eq!(s, StatusCode::OK, "{doc}");
    Ok(doc["items"][0]["key"].as_str().unwrap_or_default().to_string())
}

/// The letter the route printed for one profile, as the renderer prints it.
fn expected_letter(name: &str, lang: &str, on_behalf: bool) -> anyhow::Result<Vec<u8>> {
    let g = ownhealth_rules::gaps::load()?;
    let l = g.letter("spain").ok_or_else(|| anyhow::anyhow!("no spain letter"))?;
    Ok(ownhealth_ops::letter_pdf::render(
        g,
        l,
        &ownhealth_ops::letter_pdf::LetterIn {
            lang,
            name,
            provider: "Traumatología · Hospital Norte",
            date: "2025-11-10",
            on_behalf,
        },
    ))
}

async fn letter(a: &App, uri: &str) -> anyhow::Result<(StatusCode, http::HeaderMap, Vec<u8>)> {
    let req = Request::get(uri)
        .header(header::COOKIE, a.cookie("alex").await?)
        .body(Body::empty())?;
    a.send_raw(req).await
}

#[tokio::test]
async fn a_visit_without_a_report_is_a_gap_with_its_words_and_src() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    let (s, doc) = a.get("alex", "/profiles/alex/gaps?lang=es&as_of=2026-11-07").await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["schema"], "ownhealth.gaps/v1");
    assert!(
        doc["gaps_hash"].as_str().is_some_and(|h| h.starts_with("sha256:")),
        "{doc}"
    );
    let items = doc["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 1, "{doc:#}");
    let it = &items[0];
    assert!(key.starts_with("visit:2025-11-10:"), "{key}");
    assert_eq!(
        it["title"],
        "La visita del 2025-11-10 (Traumatología · Hospital Norte) no tiene informe archivado"
    );
    assert_eq!(it["letter"], "spain");
    assert!(it["src"][0].as_str().is_some_and(|s| s.starts_with("src_")), "{it}");
    assert_eq!(it["cite"], "https://eur-lex.europa.eu/eli/reg/2016/679/oj#art_15");
    let (s, v) = a.get("alex", "/profiles/alex/gaps?lang=xx").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    // the audit row names the document's hash, never a provider
    let n = a
        .count("select count(*) from audit_event where tool = 'GET /api/profiles/{p}/gaps' and resource_type = 'gaps'")
        .await?;
    assert!(n >= 2, "{n}");
    Ok(())
}

#[tokio::test]
async fn the_letter_prints_and_is_audited_without_the_name_or_the_provider() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    for lang in ["es", "en"] {
        let (s, h, pdf) = letter(&a, &format!("/profiles/alex/gaps/{key}/letter.pdf?lang={lang}")).await?;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&pdf));
        assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert!(pdf.starts_with(b"%PDF-"));
    }
    type Row = (
        String,
        String,
        Option<String>,
        Option<Vec<String>>,
        Option<Vec<String>>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "select via, action, resource_type, resource_ids, src_ids, args_summary from audit_event \
         where tool = 'GET /api/profiles/{p}/gaps/{key}/letter.pdf' order by id",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(rows.len(), 2);
    let (via, action, kind, ids, srcs, args) = &rows[0];
    assert_eq!(
        (via.as_str(), action.as_str(), kind.as_deref()),
        ("export", "export", Some("gap_letter"))
    );
    assert_eq!(ids.as_deref(), Some(&[key.clone()][..]));
    assert_eq!(srcs.as_ref().map(Vec::len), Some(1));
    assert_eq!(args.as_deref(), Some("letter=spain;lang=es"));
    // no payload: neither the patient's name nor the provider is anywhere in the audit log
    let leaked = a
        .count(
            "select count(*) from audit_event where row_to_json(audit_event)::text ilike '%Hospital Norte%' \
             or row_to_json(audit_event)::text ilike '%Rivera%'",
        )
        .await?;
    assert_eq!(leaked, 0);
    Ok(())
}

/// No identity number exists anywhere: the letter takes the language and nothing else, and no column
/// of the schema holds one.
#[tokio::test]
async fn no_identity_number_is_ever_sent_or_stored() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    let (s, _, body) = letter(
        &a,
        &format!("/profiles/alex/gaps/{key}/letter.pdf?lang=es&id_number=00000000T"),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let v: Value = serde_json::from_slice(&body)?;
    assert_eq!(v["detail"][0]["type"], "extra_forbidden", "{v}");
    let (s, _, _) = letter(
        &a,
        &format!("/profiles/alex/gaps/{key}/letter.pdf?address=Calle%20Falsa"),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let columns = a
        .count(
            "select count(*) from information_schema.columns where table_schema = 'public' and column_name ~* \
             '(^|_)(dni|nie|nif|passport|id_number|identity_number|document_number|national_id|address)($|_)'",
        )
        .await?;
    assert_eq!(columns, 0, "a column for an identity number or an address");
    Ok(())
}

#[tokio::test]
async fn no_letter_for_an_unknown_gap_or_a_country_without_one() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    let (s, _, _) = letter(&a, "/profiles/alex/gaps/visit:2020-01-01:00000000/letter.pdf").await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    sqlx::query("update profile set country = 'US' where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let (_, doc) = a.get("alex", "/profiles/alex/gaps?lang=en").await?;
    assert_eq!(doc["items"][0]["key"], key.as_str(), "the gap stays");
    assert!(doc["items"][0].get("letter").is_none(), "{doc}");
    let (s, _, _) = letter(&a, &format!("/profiles/alex/gaps/{key}/letter.pdf")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

/// The letter is the person's own for an adult, and their legal representative's for a minor (Lucía,
/// born 2017); a deceased person's record gets the gap with no letter.
#[tokio::test]
async fn a_minors_letter_is_the_representatives_and_a_deceased_record_has_none() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    let (s, _, pdf) = letter(&a, &format!("/profiles/alex/gaps/{key}/letter.pdf?lang=es")).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(
        pdf == expected_letter("Alex Rivera", "es", false)?,
        "an adult's letter is their own"
    );
    let lkey = visit_of(&a, "lucia").await?;
    let (s, _, pdf) = letter(&a, &format!("/profiles/lucia/gaps/{lkey}/letter.pdf?lang=es")).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(
        pdf == expected_letter("Lucía Rivera", "es", true)?,
        "a minor's letter is not the representative's"
    );
    sqlx::query("update profile set deceased = true where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let (_, doc) = a.get("alex", "/profiles/alex/gaps?lang=en&as_of=2026-11-07").await?;
    assert_eq!(doc["items"][0]["key"], key.as_str(), "the gap stays: {doc}");
    assert!(doc["items"][0].get("letter").is_none(), "{doc}");
    let (s, _, _) = letter(&a, &format!("/profiles/alex/gaps/{key}/letter.pdf")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

/// A hole whose edge is a lab value needs read:labs: a caregiver whose grant leaves it out gets the
/// document of a profile without those values, so no hole and no count of one, only the notice that
/// names read:labs whatever the profile holds, and still the hash.
#[tokio::test]
async fn a_hole_at_a_lab_value_needs_read_labs() -> R {
    use ownhealth_core::access::{Scopes, all_scopes, set_grant};
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    for (value, day) in [("120", "2023-01-10"), ("118", "2024-06-01")] {
        let o = lane_i::obs(carmen, value, json!({"day": day}));
        commit_observation(
            &mut c,
            &o,
            &SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person"),
        )
        .await?;
    }
    let uri = "/profiles/carmen/gaps?lang=en&as_of=2026-11-07";
    let (s, doc) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{doc}");
    assert_eq!(doc["items"][0]["key"], "hole:2023-01-10:2024-06-01", "{doc}");
    assert_eq!(doc["items"][0]["labs"], true, "{doc}");
    assert_eq!(doc["withheld"], 0);
    let cats: Scopes = all_scopes().into_iter().filter(|s| s != "read:labs").collect();
    set_grant(
        &mut c,
        a.family.user("alex"),
        carmen,
        "caregiver",
        Some(&cats),
        None,
        None,
    )
    .await?;
    drop(c);
    let (s, doc) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{doc}");
    assert_eq!(doc["items"], json!([]), "{doc}");
    assert_eq!(doc["withheld"], 0, "{doc}");
    assert_eq!(doc["withheld_scopes"], json!(["read:labs"]), "{doc}");
    assert!(
        doc["gaps_hash"].as_str().is_some_and(|h| h.starts_with("sha256:")),
        "{doc}"
    );
    Ok(())
}

/// What the person decides on the Due list shows on the Gaps card: a snoozed gap moves to `hidden`
/// with its decision, and a copy that came back with no date or provider marks it done.
#[tokio::test]
async fn a_due_decision_on_a_gap_shows_on_the_card() -> R {
    let a = app().await?;
    let key = visit(&a).await?;
    let due_key = format!("gap:{key}");
    let until = (ownhealth_core::access::today_utc() + chrono::Duration::days(30)).to_string();
    let (s, v) = a
        .post(
            "alex",
            &format!("/profiles/alex/due/{due_key}/decision"),
            Some(json!({"kind": "snooze", "until": until})),
        )
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, doc) = a.get("alex", "/profiles/alex/gaps?lang=en").await?;
    assert_eq!(doc["items"], json!([]), "{doc}");
    assert_eq!(doc["hidden"][0]["key"], key.as_str(), "{doc}");
    assert_eq!(doc["hidden"][0]["decision"]["kind"], "snooze", "{doc}");
    assert_eq!(doc["hidden"][0]["decision"]["until"], until.as_str(), "{doc}");
    assert!(
        doc["hidden"][0]["title"]
            .as_str()
            .is_some_and(|t| t.contains("2025-11-10")),
        "{doc}"
    );
    // the copy the letter asked for, uploaded with no date and no provider
    let copy: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode(repeat('ab', 32), 'hex'), 'copia.pdf', 'application/pdf', 10, 'other') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/profiles/alex/due/{due_key}/decision"),
            Some(json!({"kind": "done", "evidence": {"table": "document", "id": copy}})),
        )
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, doc) = a.get("alex", "/profiles/alex/gaps?lang=en").await?;
    assert_eq!(doc["hidden"][0]["decision"]["kind"], "done", "{doc}");
    // a screening still needs the day the document shows: due_actions.rs refuses this same upload
    Ok(())
}

/// The letter prints the patient's name, so only the person in the web app gets it: an access token
/// is refused on this route whatever its identity mode, since tokens work only on /mcp, where the
/// identity mode applies. The same request from the session gets the letter.
#[tokio::test]
async fn an_access_token_gets_no_letter_in_any_identity_mode() -> R {
    use ownhealth_auth::tokens::{TokenIn, create_token};
    let a = app().await?;
    let key = visit(&a).await?;
    let (s, _, _) = letter(&a, &format!("/profiles/alex/gaps/{key}/letter.pdf")).await?;
    assert_eq!(s, StatusCode::OK);
    for mode in ["full", "pseudonymous", "minimal"] {
        let mut c = a.conn().await?;
        let t = create_token(
            &mut c,
            &TokenIn {
                user_id: a.family.user("alex"),
                label: "agent",
                profile_ids: vec![a.family.profile("alex")],
                scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
                default_profile: None,
                days: 30,
                identity_mode: mode,
                lang: "en",
                units: "si",
            },
        )
        .await?;
        drop(c);
        let req = Request::get(format!("/profiles/alex/gaps/{key}/letter.pdf"))
            .header(header::AUTHORIZATION, format!("Bearer {}", t.plaintext))
            .body(Body::empty())?;
        let (s, v) = a.send(req).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{mode} {v}");
        assert_eq!(v["detail"]["code"], "forbidden", "{mode} {v}");
    }
    Ok(())
}

async fn grant_reader(a: &App, extra: &[&str]) -> R {
    let mut c = a.conn().await?;
    let scopes = ownhealth_core::access::scope_set(
        ["read:summary", "read:records"]
            .into_iter()
            .chain(extra.iter().copied()),
    );
    ownhealth_core::access::set_grant(
        &mut c,
        a.family.user("sam"),
        a.family.profile("carmen"),
        "caregiver",
        Some(&scopes),
        None,
        None,
    )
    .await?;
    Ok(())
}

async fn report(a: &App, date: &str) -> anyhow::Result<uuid::Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, reported_at, provider_name) \
         values ($1, $2, sha256(convert_to($3, 'UTF8')), 'application/pdf', 10, 'other', \
         $3::text::date + time '12:00', 'Hospital Norte') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("carmen"))
    .bind(date)
    .fetch_one(&a.rt.pool)
    .await?)
}

async fn classify(a: &App, doc: uuid::Uuid, kind: &str, flags: &Value) -> R {
    sqlx::query("update document set doc_type = $2, flags = $3 where id = $1")
        .bind(doc)
        .bind(kind)
        .bind(flags)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

const DUE: &str = "/profiles/carmen/due?lang=en";
const GAPS: &str = "/profiles/carmen/gaps?lang=en";
const SCREENING: &str = "/profiles/carmen/due/es.cancer.breast/decision";

fn screening(doc: &Value) -> &Value {
    doc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["key"] == "es.cancer.breast")
        .expect("screening")
}

async fn records_status(a: &App) -> anyhow::Result<Option<Value>> {
    let mut c = a.conn().await?;
    let pid = a.family.profile("carmen");
    let today = ownhealth_core::access::today_utc();
    let body = ownhealth_rules::build_state(&mut c, pid, today, None).await?;
    let pack = ownhealth_rules::load_pack()?;
    let scopes = ownhealth_core::access::scope_set(["read:summary", "read:records"]);
    Ok(ownhealth_rules::prevention::status_section(
        &mut c,
        pid,
        today,
        &body,
        &pack,
        &ownhealth_core::visibility::Audience::of_scopes(&scopes),
    )
    .await?)
}

#[tokio::test]
async fn document_visibility_rebuilds_done_for_each_reader() -> R {
    let a = app().await?;
    grant_reader(&a, &[]).await?;
    let day = (ownhealth_core::access::today_utc() - chrono::Duration::days(10)).to_string();
    let id = report(&a, &day).await?;
    let status = records_status(&a).await?;
    let (s, control) = a.get("sam", DUE).await?;
    assert_eq!(s, StatusCode::OK);
    let body = json!({"kind": "done", "reason": "Filed copy", "evidence": {"table": "document", "id": id}});
    let (s, v) = a.post("sam", SCREENING, Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, done) = a.get("sam", DUE).await?;
    assert_eq!(screening(&done)["status"], "up_to_date");
    assert_eq!(screening(&done)["decision"]["evidence"]["id"], json!(id));
    assert_eq!(screening(&done)["last"]["date"], day);
    assert_ne!(records_status(&a).await?, status);
    for (kind, flags, scope) in [
        ("other", json!({"sensitive": true}), "read:sensitive"),
        ("lab_report", json!({}), "read:labs"),
        ("other", json!({"cgm_csv": {}}), "read:wearables"),
    ] {
        classify(&a, id, kind, &flags).await?;
        grant_reader(&a, &[]).await?;
        assert_eq!(a.get("sam", DUE).await?.1, control, "{scope}");
        assert_eq!(records_status(&a).await?, status, "{scope}");
        grant_reader(&a, &[scope]).await?;
        let (_, restored) = a.get("sam", DUE).await?;
        if scope == "read:sensitive" {
            // a sensitive document proves nothing for anyone, as a record tagged sensitive does not
            assert_eq!(restored, control, "{scope}");
        } else {
            assert_eq!(screening(&restored), screening(&done), "{scope}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn document_visibility_blocks_unreadable_new_evidence() -> R {
    let a = app().await?;
    grant_reader(&a, &[]).await?;
    let id = report(&a, "2025-11-12").await?;
    let body = json!({"kind": "done", "evidence": {"table": "document", "id": id}});
    for (kind, flags) in [
        ("lab_report", json!({})),
        ("other", json!({"cgm_csv": {}})),
        ("other", json!({"sensitive": true})),
    ] {
        classify(&a, id, kind, &flags).await?;
        let (s, v) = a.post("sam", SCREENING, Some(body.clone())).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(v["detail"]["code"], "evidence_refused");
        assert!(v["detail"]["message"].as_str().is_some_and(|m| m.contains("evidence")));
    }
    // read:sensitive opens the document, but a sensitive one is no evidence, as a sensitive record
    grant_reader(&a, &["read:sensitive"]).await?;
    let (s, v) = a.post("sam", SCREENING, Some(body)).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["detail"]["code"], "evidence_refused");
    Ok(())
}

#[tokio::test]
async fn document_visibility_precedes_gap_boundaries_and_visit_matching() -> R {
    let a = app().await?;
    grant_reader(&a, &[]).await?;
    let key = visit_of(&a, "carmen").await?;
    let (_, gaps) = a.get("sam", GAPS).await?;
    let (_, due) = a.get("sam", DUE).await?;
    let edge = report(&a, "2021-02-03").await?;
    let provider = report(&a, "2025-11-12").await?;
    let uri = format!("/profiles/carmen/gaps/{key}/letter.pdf");
    for (kind, flags, scope) in [
        ("lab_report", json!({}), "read:labs"),
        ("other", json!({"cgm_csv": {}}), "read:wearables"),
    ] {
        for id in [edge, provider] {
            classify(&a, id, kind, &flags).await?;
        }
        grant_reader(&a, &[]).await?;
        assert_eq!(a.get("sam", GAPS).await?.1, gaps, "{scope}");
        assert_eq!(a.get("sam", DUE).await?.1, due, "{scope}");
        let req = Request::get(&uri)
            .header(header::COOKIE, a.cookie("sam").await?)
            .body(Body::empty())?;
        assert_eq!(a.send_raw(req).await?.0, StatusCode::OK);
        grant_reader(&a, &[scope]).await?;
        let (_, visible) = a.get("sam", GAPS).await?;
        assert_eq!(visible["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(visible["items"][0]["key"], "hole:2021-02-03:2025-11-10");
        assert_eq!(visible["items"][0]["documents"], json!([edge]));
        let (_, shown) = a.get("sam", DUE).await?;
        assert!(shown.to_string().contains("gap:hole:2021-02-03:2025-11-10"));
        assert!(!shown.to_string().contains(&key));
        let req = Request::get(&uri)
            .header(header::COOKIE, a.cookie("sam").await?)
            .body(Body::empty())?;
        assert_eq!(a.send_raw(req).await?.0, StatusCode::NOT_FOUND);
    }
    Ok(())
}

#[tokio::test]
async fn document_visibility_reopens_visit_and_lab_decisions_for_the_reader() -> R {
    let a = app().await?;
    grant_reader(&a, &["read:labs"]).await?;
    let key = visit_of(&a, "carmen").await?;
    // Outside the matching window, so the decision alone closes the visit.
    let id = report(&a, "2025-11-01").await?;
    let draw = "/profiles/carmen/next-draw?lang=en";
    let (_, gaps) = a.get("sam", GAPS).await?;
    let (_, plan) = a.get("sam", draw).await?;
    assert!(plan["sections"].as_array().is_some_and(|ss| !ss.is_empty()));
    for item in [format!("gap:{key}"), "never:lipid.lpa.once_adult:lpa".into()] {
        let uri = format!("/profiles/carmen/due/{item}/decision");
        let body = json!({"kind": "done", "evidence": {"table": "document", "id": id}});
        let (s, v) = a.post("sam", &uri, Some(body)).await?;
        assert_eq!(s, StatusCode::CREATED, "{v}");
    }
    let (_, done) = a.get("sam", GAPS).await?;
    assert_eq!(done["hidden"][0]["decision"]["evidence"]["id"], json!(id));
    let (_, closed) = a.get("sam", draw).await?;
    assert_ne!(closed["sections"], plan["sections"]);
    classify(&a, id, "other", &json!({"sensitive": true})).await?;
    assert_eq!(a.get("sam", GAPS).await?.1, gaps);
    assert_eq!(a.get("sam", draw).await?.1, plan);
    // read:sensitive changes nothing: a sensitive document is no evidence for any reader
    grant_reader(&a, &["read:labs", "read:sensitive"]).await?;
    assert_eq!(a.get("sam", GAPS).await?.1, gaps);
    assert_eq!(a.get("sam", draw).await?.1, plan);
    // once the document is no longer sensitive, the same decisions hold again without a new write
    grant_reader(&a, &["read:labs"]).await?;
    classify(&a, id, "other", &json!({})).await?;
    assert_eq!(a.get("sam", GAPS).await?.1, done);
    assert_eq!(a.get("sam", draw).await?.1, closed);
    Ok(())
}

/// What a records reader without read:labs gets from /gaps, /due and the status Due section.
async fn lists_without_labs(a: &App) -> anyhow::Result<(Value, Value, Option<Value>)> {
    grant_reader(a, &[]).await?;
    Ok((
        a.get("sam", GAPS).await?.1,
        a.get("sam", DUE).await?.1,
        records_status(a).await?,
    ))
}

/// /gaps, /due and the Due section of get_health_status give a reader without read:labs exactly
/// what a database without the lab values gives: a lab value inside a hole neither splits it nor
/// moves a count, and a lab value that counts for a screening neither hides nor withholds it.
#[tokio::test]
async fn a_reader_without_labs_gets_the_lists_of_a_profile_without_lab_values() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    visit_of(&a, "carmen").await?;
    report(&a, "2020-01-15").await?;
    let mut c = a.conn().await?;
    for (value, day) in [("120", "2022-03-10"), ("118", "2024-06-01")] {
        let o = lane_i::obs(carmen, value, json!({"day": day}));
        commit_observation(
            &mut c,
            &o,
            &SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person"),
        )
        .await?;
    }
    drop(c);
    grant_reader(&a, &["read:labs"]).await?;
    let (_, labs_gaps) = a.get("sam", GAPS).await?;
    let (_, labs_due) = a.get("sam", DUE).await?;
    let hidden = lists_without_labs(&a).await?;

    sqlx::query("delete from observation where profile_id = $1")
        .bind(carmen)
        .execute(&a.rt.pool)
        .await?;
    // a reader with read:labs sees the difference, so the deleted rows did shape the lists
    grant_reader(&a, &["read:labs"]).await?;
    assert_ne!(a.get("sam", GAPS).await?.1, labs_gaps);
    assert_ne!(a.get("sam", DUE).await?.1, labs_due);
    let control = lists_without_labs(&a).await?;
    assert_eq!(hidden.0, control.0, "/gaps");
    assert_eq!(hidden.1, control.1, "/due");
    assert_eq!(hidden.2, control.2, "status due section");
    assert_eq!(hidden.0["withheld"], 0, "{}", hidden.0);
    assert_eq!(hidden.0["withheld_scopes"], json!(["read:labs"]));
    assert_eq!(hidden.1["withheld_scopes"], json!(["read:labs"]));
    Ok(())
}

/// A decision whose evidence the writer may not read stays as it is: a new decision and an undo get
/// the answers an unknown item and a missing decision get, word for word, and the readers who see the
/// evidence still see the decision.
#[tokio::test]
async fn a_decision_on_hidden_evidence_is_neither_replaced_nor_revealed() -> R {
    let a = app().await?;
    grant_reader(&a, &["read:labs"]).await?;
    let id = report(&a, "2025-11-01").await?;
    classify(&a, id, "lab_report", &json!({})).await?;
    let body = json!({"kind": "done", "evidence": {"table": "document", "id": id}});
    let (s, v) = a.post("sam", SCREENING, Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, done) = a.get("sam", DUE).await?;
    assert_eq!(screening(&done)["decision"]["evidence"]["id"], json!(id));

    // without read:labs the item reads as open, and every write about it reads as unknown
    grant_reader(&a, &[]).await?;
    let (_, open) = a.get("sam", DUE).await?;
    assert!(screening(&open).get("decision").is_none(), "{open}");
    let until = (ownhealth_core::access::today_utc() + chrono::Duration::days(30)).to_string();
    let snooze = json!({"kind": "snooze", "until": until});
    let unknown = a
        .post(
            "sam",
            "/profiles/carmen/due/no.such.item/decision",
            Some(snooze.clone()),
        )
        .await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
    assert_eq!(a.post("sam", SCREENING, Some(snooze)).await?, unknown);
    let dismiss = json!({"kind": "dismiss", "reason": "Done elsewhere"});
    assert_eq!(a.post("sam", SCREENING, Some(dismiss)).await?, unknown);
    let cookie = a.cookie("sam").await?;
    let delete = |uri: &str| -> anyhow::Result<Request<Body>> {
        Ok(Request::delete(uri)
            .header(header::COOKIE, cookie.as_str())
            .body(Body::empty())?)
    };
    let missing = a.send(delete("/profiles/carmen/due/no.such.item/decision")?).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{}", missing.1);
    assert_eq!(a.send(delete(SCREENING)?).await?, missing);

    let n = a
        .count("select count(*) from prevention_decision where item_key = 'es.cancer.breast' and status = 'current' and kind = 'done'")
        .await?;
    assert_eq!(n, 1, "the decision stays in force");
    grant_reader(&a, &["read:labs"]).await?;
    assert_eq!(screening(&a.get("sam", DUE).await?.1), screening(&done));
    Ok(())
}

/// Alex's grant on Sam's profile, with exactly these scopes (alex is a viewer there).
async fn alex_on_sam(a: &App, scopes: &[&str]) -> R {
    let mut c = a.conn().await?;
    ownhealth_core::access::set_grant(
        &mut c,
        a.family.user("alex"),
        a.family.profile("sam"),
        "viewer",
        Some(&ownhealth_core::access::scope_set(scopes.iter().copied())),
        None,
        None,
    )
    .await?;
    Ok(())
}

/// GET /due for a reader without read:records draws on nothing that needs it: neither an answer
/// (hysterectomy) nor a lab value moves the list or `withheld`, while a records reader sees both.
#[tokio::test]
async fn a_reader_without_records_learns_nothing_from_answers_or_labs_on_due() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let due = "/profiles/sam/due?lang=en";
    let readers: [&[&str]; 3] = [
        &["read:summary"],
        &["read:summary", "read:labs"],
        &["read:summary", "read:records", "read:labs"],
    ];
    let mut before = Vec::new();
    for scopes in readers {
        alex_on_sam(&a, scopes).await?;
        before.push(a.get("alex", due).await?.1);
    }
    let req = Request::put("/profiles/sam/prevention-answers?lang=en")
        .header(header::COOKIE, a.cookie("sam").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"hysterectomy": "yes"}).to_string()))?;
    let (s, v) = a.send(req).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    // a recent value: the analyte's never-measured gap closes rather than turning stale
    let day = (ownhealth_core::access::today_utc() - chrono::Duration::days(10)).to_string();
    let mut c = a.conn().await?;
    let o = lane_i::obs(a.family.profile("sam"), "120", json!({"day": day}));
    commit_observation(
        &mut c,
        &o,
        &SrcRef::New(lane_i::manual_src()),
        CommitOptions::new("person"),
    )
    .await?;
    drop(c);
    for (scopes, before) in readers.into_iter().zip(&before) {
        alex_on_sam(&a, scopes).await?;
        let (s, after) = a.get("alex", due).await?;
        assert_eq!(s, StatusCode::OK, "{after}");
        if scopes.contains(&"read:records") {
            // the control: the answer and the lab value did change the list
            assert_ne!(&after, before, "{scopes:?}");
        } else {
            assert_eq!(&after, before, "{scopes:?}");
            assert_eq!(after["items"], json!([]), "{scopes:?} {after}");
            assert_eq!(after["withheld"], 0, "{scopes:?} {after}");
        }
    }
    Ok(())
}

/// An undo on a gap the writer cannot see (a hole a lab value bounds, for a writer without
/// read:labs) gets the answer a missing decision gets, and the owner's snooze stays; with read:labs
/// the same writer may undo it.
#[tokio::test]
async fn an_undo_on_a_hole_a_hidden_lab_bounds_reads_as_no_decision() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    for (value, day) in [("120", "2023-01-10"), ("118", "2024-06-01")] {
        let o = lane_i::obs(carmen, value, json!({"day": day}));
        commit_observation(
            &mut c,
            &o,
            &SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person"),
        )
        .await?;
    }
    drop(c);
    let hole = "/profiles/carmen/due/gap:hole:2023-01-10:2024-06-01/decision";
    let until = (ownhealth_core::access::today_utc() + chrono::Duration::days(30)).to_string();
    let (s, v) = a
        .post("alex", hole, Some(json!({"kind": "snooze", "until": until})))
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    grant_reader(&a, &[]).await?;
    let cookie = a.cookie("sam").await?;
    let delete = |uri: &str| -> anyhow::Result<Request<Body>> {
        Ok(Request::delete(uri)
            .header(header::COOKIE, cookie.as_str())
            .body(Body::empty())?)
    };
    let missing = a.send(delete("/profiles/carmen/due/gap:no-such-gap/decision")?).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{}", missing.1);
    assert_eq!(a.send(delete(hole)?).await?, missing);
    let current = "select count(*) from prevention_decision where item_key = 'gap:hole:2023-01-10:2024-06-01' \
                   and status = 'current'";
    assert_eq!(a.count(current).await?, 1, "the snooze stays in force");

    grant_reader(&a, &["read:labs"]).await?;
    let (s, v) = a.send(delete(hole)?).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(a.count(current).await?, 0);
    Ok(())
}
