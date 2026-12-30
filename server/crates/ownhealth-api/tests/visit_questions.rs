//! `/api/profiles/{p}/visit-questions`: the preview is the paper, each picked question prints once, a
//! hidden question is one that does not exist, and the sheet follows the export rules (step-up, audit,
//! no-store). People call over HTTP with real session cookies.

#[path = "auth_support.rs"]
mod support;

use ownhealth_core::blobs::sha256_of;
use ownhealth_core::langs::LANGS;
use ownhealth_ingest_pdf::textcheck::assert_text_layer;
use serde_json::{Value, json};
use support::{Client, Env, Resp};
use uuid::Uuid;

type R = anyhow::Result<()>;

const LIST: &str = "/api/profiles/alex/visit-questions";
const PREVIEW: &str = "/api/profiles/alex/visit-questions/preview";
const PDF: &str = "/api/profiles/alex/visit-questions.pdf";

/// A visit preparation note in `profile`, with `extra` fields; its id.
async fn note(who: &mut Client, profile: &str, body: &str, extra: Value) -> anyhow::Result<String> {
    let mut fields = json!({"kind": "visit_prep", "body": body});
    for (k, v) in extra.as_object().into_iter().flatten() {
        fields[k] = v.clone();
    }
    let r = who.post(&format!("/api/profiles/{profile}/notes"), &fields).await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    Ok(r.json["id"].as_str().unwrap_or_default().to_string())
}

/// An appointment of Alex with `extra` fields; its id.
async fn appointment(who: &mut Client, extra: Value) -> anyhow::Result<String> {
    let mut fields = json!({"title": "Synthetic review", "starts_at": "2030-02-12T10:30:00+01:00"});
    for (k, v) in extra.as_object().into_iter().flatten() {
        fields[k] = v.clone();
    }
    let r = who.post("/api/profiles/alex/appointments", &fields).await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    Ok(r.json["id"].as_str().unwrap_or_default().to_string())
}

/// Every (id, text) a list answer holds, in its order.
fn listed(r: &Resp) -> Vec<(String, String)> {
    assert_eq!(r.status, 200, "{:?}", r.json);
    let word = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let notes = r.json["items"].as_array().cloned().unwrap_or_default();
    notes
        .iter()
        .flat_map(|n| n["questions"].as_array().cloned().unwrap_or_default())
        .map(|q| (word(&q["id"]), word(&q["text"])))
        .collect()
}

fn texts(r: &Resp) -> Vec<String> {
    listed(r).into_iter().map(|(_, text)| text).collect()
}

fn solid(s: &str) -> String {
    s.split_whitespace().collect()
}

/// The paper's text without its page footers and without spaces, so a wrapped line reads as one.
fn paper(sheet: &Value, pdf: &[u8]) -> String {
    let word = |k: &str| sheet[k].as_str().unwrap_or_default();
    let footer = format!(" · {} · {}", word("title"), word("person"));
    let lines = assert_text_layer(pdf, |_| Ok(()));
    lines
        .iter()
        .filter(|l| !l.ends_with(&footer))
        .map(|l| solid(l))
        .collect()
}

/// All the preview shows, in the order it shows it.
fn shown(sheet: &Value) -> String {
    let mut out: String = ["title", "person", "prepared", "notice", "unprintable"]
        .iter()
        .filter_map(|k| sheet[*k].as_str())
        .map(solid)
        .collect();
    for q in sheet["questions"].as_array().into_iter().flatten() {
        out.push_str(&solid(q.as_str().unwrap_or_default()));
    }
    out
}

/// Sam reads Alex's records, never the sensitive ones.
async fn sam_reads_records(env: &Env) -> R {
    sqlx::query(
        "update profile_grant set role = 'caregiver', categories = array['read:summary', 'read:records'] \
         where user_id = $1 and profile_id = $2",
    )
    .bind(env.user("sam"))
    .bind(env.profile("alex"))
    .execute(env.pool())
    .await?;
    Ok(())
}

const ROWS: &str = "select count(*) from audit_event where tool like '%visit-questions%'";
const EXPORTS: &str = "select count(*) from audit_event where tool like '%visit-questions%' and action = 'export'";

#[tokio::test]
async fn the_preview_is_the_paper_and_each_picked_question_prints_once() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    note(
        &mut alex,
        "alex",
        "- Is 10⁹/L high for me?\n\n- Not picked, ever?\n- ¿Sigo con la dosis de 1.5 mg?",
        json!({"effective_at": "2026-11-02T09:00:00Z"}),
    )
    .await?;
    note(
        &mut alex,
        "alex",
        "When is the next test? 你",
        json!({"effective_at": "2026-11-01T09:00:00Z"}),
    )
    .await?;
    let all = listed(&alex.get(LIST).await?);
    assert_eq!(all.len(), 4, "{all:?}");
    // out of order and twice: the sheet keeps the notes' order and prints each once
    let ids = json!([all[3].0, all[2].0, all[0].0, all[3].0]);
    for lang in LANGS {
        let preview = alex.post(PREVIEW, &json!({"ids": ids, "lang": lang})).await?;
        assert_eq!(preview.status, 200, "{lang}: {:?}", preview.json);
        assert_eq!(preview.header("cache-control"), "no-store");
        let sheet = &preview.json;
        assert_eq!(sheet["lang"], json!(lang));
        assert_eq!(
            sheet["questions"],
            json!([
                "Is 10^9/L high for me?",
                "¿Sigo con la dosis de 1.5 mg?",
                "When is the next test? ?"
            ]),
            "{lang}"
        );
        assert!(
            sheet["unprintable"].is_string(),
            "{lang}: the lost character is not told"
        );
        let body = json!({"ids": ids, "lang": lang, "sha256": sheet["sha256"]});
        let pdf = alex.post(PDF, &body).await?;
        assert_eq!(pdf.status, 200, "{lang}: {:?}", pdf.json);
        assert_eq!(pdf.header("content-type"), "application/pdf");
        assert_eq!(pdf.header("cache-control"), "no-store");
        let name = pdf.header("content-disposition");
        assert!(
            name.contains(&format!("ownhealth-visit-questions-alex-{lang}-")),
            "{name}"
        );
        assert_eq!(sheet["sha256"], json!(sha256_of(&pdf.bytes)), "{lang}");
        let text = paper(sheet, &pdf.bytes);
        assert_eq!(text, shown(sheet), "{lang}");
        assert!(!text.contains("Notpicked"), "{lang}: {text}");
    }
    Ok(())
}

#[tokio::test]
async fn long_and_many_questions_run_over_pages_and_none_is_cut() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let many: Vec<String> = (0..90).map(|i| format!("Synthetic question q{i:02}x?")).collect();
    note(&mut alex, "alex", &many.join("\n"), json!({})).await?;
    // 3,999 characters in one line, within a note's limit
    let long = (0..400).map(|i| format!("word{i:05}")).collect::<Vec<_>>().join(" ");
    note(&mut alex, "alex", &long, json!({})).await?;
    let all = listed(&alex.get(LIST).await?);
    assert_eq!(all.len(), 91);
    let ids: Vec<&String> = all.iter().map(|(id, _)| id).collect();
    for lang in ["en", "es"] {
        let body = json!({"ids": ids, "lang": lang});
        let preview = alex.post(PREVIEW, &body).await?;
        assert_eq!(preview.status, 200, "{:?}", preview.json);
        assert!(preview.json["pages"].as_u64() > Some(3), "{}", preview.json["pages"]);
        let pdf = alex.post(PDF, &body).await?;
        let text = paper(&preview.json, &pdf.bytes);
        assert_eq!(text, shown(&preview.json), "{lang}");
        for (_, q) in &all {
            assert_eq!(text.matches(&solid(q)).count(), 1, "{lang}: {q}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_question_the_reader_cannot_see_is_one_that_does_not_exist() -> R {
    let env = Env::new(true).await?;
    sam_reads_records(&env).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    note(&mut alex, "alex", "Open question?", json!({})).await?;
    let hidden = note(
        &mut alex,
        "alex",
        "Private question?",
        json!({"sensitivity": ["mental_health"]}),
    )
    .await?;
    let corrected = note(&mut alex, "alex", "Earlier words?", json!({})).await?;
    let r = alex
        .post(
            &format!("/api/profiles/alex/notes/{corrected}/correct"),
            &json!({"kind": "visit_prep", "body": "Later words?", "reason": "Synthetic correction"}),
        )
        .await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    let retracted = note(&mut alex, "alex", "Withdrawn question?", json!({})).await?;
    let r = alex
        .post(
            &format!("/api/profiles/alex/notes/{retracted}/retract"),
            &json!({"reason": "Synthetic mistake"}),
        )
        .await?;
    assert!(r.status.is_success(), "{:?}", r.json);
    // Sam owns this one, on his own profile
    let elsewhere = note(&mut sam, "sam", "Question of another profile?", json!({})).await?;
    let other_kind = alex
        .post(
            "/api/profiles/alex/notes",
            &json!({"kind": "doctor_brief", "body": "No question"}),
        )
        .await?;
    assert_eq!(other_kind.status, 201, "{:?}", other_kind.json);
    let other_kind = other_kind.json["id"].as_str().unwrap_or_default().to_string();

    let mut own = texts(&alex.get(LIST).await?);
    own.sort();
    assert_eq!(own, ["Later words?", "Open question?", "Private question?"]);
    let seen = listed(&sam.get(LIST).await?);
    let mut words: Vec<&str> = seen.iter().map(|(_, text)| text.as_str()).collect();
    words.sort_unstable();
    assert_eq!(words, ["Later words?", "Open question?"]);
    let open = seen
        .iter()
        .find(|(_, t)| t == "Open question?")
        .map(|(id, _)| id.clone());
    let open = open.unwrap_or_default();

    // what Sam can read previews and prints, and the sensitive one does for Alex
    for path in [PREVIEW, PDF] {
        let r = sam.post(path, &json!({"ids": [open]})).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        let r = alex.post(path, &json!({"ids": [format!("note:{hidden}:1")]})).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    }

    let before = env.scalar_i64(ROWS).await?;
    let missing = format!("note:{}:1", Uuid::new_v4());
    for path in [PREVIEW, PDF] {
        let want = sam.post(path, &json!({"ids": [missing]})).await?;
        assert_eq!(
            (want.status.as_u16(), want.code()),
            (404, "visit_questions_unavailable"),
            "{:?}",
            want.json
        );
        for id in [
            format!("note:{hidden}:1"),
            format!("note:{corrected}:1"),
            format!("note:{retracted}:1"),
            format!("note:{elsewhere}:1"),
            format!("note:{other_kind}:1"),
            format!("{}2", open.trim_end_matches('1')),
            "not an id".to_string(),
        ] {
            // alone, and beside one that can be read: nothing prints in part
            for ids in [json!([id]), json!([open, id])] {
                let r = sam.post(path, &json!({"ids": ids})).await?;
                assert_eq!((r.status, &r.json), (want.status, &want.json), "{path} {ids}");
            }
        }
    }
    assert_eq!(env.scalar_i64(ROWS).await?, before, "a refusal wrote an audit row");
    Ok(())
}

#[tokio::test]
async fn the_sheet_needs_the_records_scope_and_a_selection_it_can_hold() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let empty = alex.get(LIST).await?;
    assert_eq!(empty.status, 200, "{:?}", empty.json);
    assert_eq!(empty.json["items"], json!([]));
    let max = empty.json["max"].as_u64().unwrap_or_default();
    assert_eq!(max, 200);
    let many: Vec<String> = (0..=max).map(|i| format!("Q{i}?")).collect();
    note(&mut alex, "alex", &many.join("\n"), json!({})).await?;
    let ids: Vec<String> = listed(&alex.get(LIST).await?).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids.len(), 201);

    for path in [PREVIEW, PDF] {
        for body in [
            json!({"ids": []}),
            json!({}),
            json!({"ids": ids}),
            json!({"ids": [ids[0]], "lang": "xx"}),
        ] {
            let r = alex.post(path, &body).await?;
            assert_eq!(r.status, 422, "{path}: {:?}", r.json);
        }
        let r = alex.post(path, &json!({"ids": ids[..200]})).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        // Sam reads the summary only
        let r = sam.post(path, &json!({"ids": [ids[0]]})).await?;
        assert_eq!((r.status.as_u16(), r.code()), (403, "insufficient_scope"), "{path}");
    }
    let r = sam.get(LIST).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "insufficient_scope"));
    let r = alex.get(&format!("{LIST}?appointment_id=nonsense")).await?;
    assert_eq!(r.status, 422, "{:?}", r.json);
    Ok(())
}

#[tokio::test]
async fn copies_of_one_id_count_towards_the_limit() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let id = format!("note:{}:1", note(&mut alex, "alex", "Still tired?", json!({})).await?);
    for path in [PREVIEW, PDF] {
        for (copies, want) in [(200, 200), (201, 422)] {
            let r = alex.post(path, &json!({"ids": vec![&id; copies]})).await?;
            assert_eq!(r.status, want, "{path}, {copies} copies: {:?}", r.json);
        }
    }
    Ok(())
}

#[tokio::test]
async fn printing_needs_a_fresh_step_up_and_writes_one_row_without_the_text() -> R {
    let env = Env::new(true).await?;
    let mut stale = env.stale(env.user("alex")).await?;
    let id = note(&mut stale, "alex", "Synthetic secret words?", json!({})).await?;
    let body = json!({"ids": [format!("note:{id}:1")], "lang": "en"});
    // the preview shows what this person reads on the notes page anyway
    let preview = stale.post(PREVIEW, &body).await?;
    assert_eq!(preview.status, 200, "{:?}", preview.json);
    let r = stale.post(PDF, &body).await?;
    assert_eq!((r.status.as_u16(), r.code()), (403, "step_up_required"), "{:?}", r.json);
    assert_eq!(env.scalar_i64(EXPORTS).await?, 0);

    let mut alex = env.as_user(env.user("alex")).await?;
    // a sheet that is not the one of the preview does not print
    let mut other = body.clone();
    other["sha256"] = json!("00");
    let r = alex.post(PDF, &other).await?;
    assert_eq!(
        (r.status.as_u16(), r.code()),
        (409, "visit_questions_changed"),
        "{:?}",
        r.json
    );
    assert_eq!(env.scalar_i64(EXPORTS).await?, 0);

    let mut same = body.clone();
    same["sha256"] = preview.json["sha256"].clone();
    let pdf = alex.post(PDF, &same).await?;
    assert_eq!(pdf.status, 200, "{:?}", pdf.json);
    let rows: Vec<(String, Vec<String>, String, i32, i32)> = sqlx::query_as(
        "select via, resource_ids, args_summary, rows_out, bytes_out from audit_event \
         where tool like '%visit-questions%' and action = 'export'",
    )
    .fetch_all(env.pool())
    .await?;
    let bytes = i32::try_from(pdf.bytes.len())?;
    assert_eq!(
        rows,
        [(
            "export".to_string(),
            vec![format!("note:{id}")],
            "lang=en;questions=1;pages=1".to_string(),
            1,
            bytes
        )]
    );
    assert_eq!(
        env.scalar_i64("select count(*) from audit_event e where e::text like '%secret words%'")
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn an_appointment_lists_its_preparation_and_its_notes() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let both = appointment(&mut alex, json!({"prep": "- Ask about ferritin?\n- Same words?"})).await?;
    let prep_only = appointment(
        &mut alex,
        json!({"prep": "- Adjust dose?", "starts_at": "2030-03-12T10:30:00+01:00"}),
    )
    .await?;
    let note_only = appointment(&mut alex, json!({"starts_at": "2030-01-12T10:30:00+01:00"})).await?;
    for (id, body) in [(&both, "Same words?"), (&note_only, "Review question?")] {
        note(&mut alex, "alex", body, json!({"appointment_id": id})).await?;
    }
    note(&mut alex, "alex", "General question?", json!({})).await?;

    for (id, want) in [
        (&both, vec!["Ask about ferritin?", "Same words?", "Same words?"]),
        (&prep_only, vec!["Adjust dose?"]),
        (&note_only, vec!["Review question?"]),
    ] {
        let r = alex.get(&format!("{LIST}?appointment_id={id}")).await?;
        assert_eq!(texts(&r), want);
    }
    let r = alex.get(&format!("{LIST}?appointment_id={}", Uuid::new_v4())).await?;
    assert_eq!(texts(&r), Vec::<String>::new());

    let r = alex.get(LIST).await?;
    let first = &r.json["items"][0];
    assert_eq!(
        (&first["kind"], &first["id"], &first["title"]),
        (&json!("appointment"), &json!(prep_only), &json!("Synthetic review"))
    );
    // the appointments' questions, latest start first, then the notes'
    let all = listed(&r);
    assert_eq!(all.len(), 6, "{all:?}");
    assert_eq!(
        all[..3].iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        [
            format!("appointment:{prep_only}:1"),
            format!("appointment:{both}:1"),
            format!("appointment:{both}:2")
        ]
    );

    // the same words in both places are two questions, and both print
    let same: Vec<&String> = all
        .iter()
        .filter(|(_, t)| t == "Same words?")
        .map(|(id, _)| id)
        .collect();
    assert_eq!(same.len(), 2);
    let body = json!({"ids": [same[0], same[1], all[0].0], "lang": "en"});
    let preview = alex.post(PREVIEW, &body).await?;
    assert_eq!(
        preview.json["questions"],
        json!(["Adjust dose?", "Same words?", "Same words?"]),
        "{:?}",
        preview.json
    );
    let pdf = alex.post(PDF, &body).await?;
    assert_eq!(pdf.status, 200, "{:?}", pdf.json);
    assert_eq!(paper(&preview.json, &pdf.bytes), shown(&preview.json));
    // the audit row names both appointments and the note, without a word of them
    let (kind, ids, args): (String, Vec<String>, String) = sqlx::query_as(
        "select resource_type, resource_ids, args_summary from audit_event \
         where tool like '%visit-questions%' and action = 'export'",
    )
    .fetch_one(env.pool())
    .await?;
    assert_eq!(
        (kind.as_str(), args.as_str()),
        ("visit_questions", "lang=en;questions=3;pages=1")
    );
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert_eq!(
        ids[..2],
        [format!("appointment:{prep_only}"), format!("appointment:{both}")]
    );
    assert!(ids[2].starts_with("note:"), "{ids:?}");
    let told = "select count(*) from audit_event e where e::text ~ 'Same words|Adjust dose|ferritin'";
    assert_eq!(env.scalar_i64(told).await?, 0);
    Ok(())
}

#[tokio::test]
async fn an_appointment_corrected_after_the_ticking_does_not_print_its_old_words() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let first = appointment(&mut alex, json!({"prep": "- Earlier words?\n- Unchanged words?"})).await?;
    let old = format!("appointment:{first}:2");
    let body = json!({"ids": [old], "lang": "en"});
    let preview = alex.post(PREVIEW, &body).await?;
    assert_eq!(preview.status, 200, "{:?}", preview.json);

    let r = alex
        .post(
            &format!("/api/profiles/alex/appointments/{first}/correct"),
            &json!({"title": "Synthetic review", "starts_at": "2030-02-13T10:30:00+01:00",
                    "prep": "- Later words?\n- Unchanged words?", "keep_link": true, "reason": "Moved"}),
        )
        .await?;
    assert_eq!(r.status, 201, "{:?}", r.json);
    let second = r.json["id"].as_str().unwrap_or_default().to_string();

    let unknown = json!({"ids": [format!("appointment:{}:1", Uuid::new_v4())]});
    let mut seen = body.clone();
    seen["sha256"] = preview.json["sha256"].clone();
    for path in [PREVIEW, PDF] {
        let want = alex.post(path, &unknown).await?;
        assert_eq!(
            (want.status.as_u16(), want.code()),
            (404, "visit_questions_unavailable")
        );
        // even the line whose words did not change: its id named the earlier version
        let r = alex.post(path, &seen).await?;
        assert_eq!((r.status, &r.bytes), (want.status, &want.bytes), "{path}");
        let r = alex
            .post(path, &json!({"ids": [format!("appointment:{second}:2")]}))
            .await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    }
    // either version's id filters to the current text
    for id in [&first, &second] {
        let r = alex.get(&format!("{LIST}?appointment_id={id}")).await?;
        assert_eq!(texts(&r), ["Later words?", "Unchanged words?"]);
    }

    let r = alex
        .post(
            &format!("/api/profiles/alex/appointments/{second}/retract"),
            &json!({"reason": "Synthetic mistake"}),
        )
        .await?;
    assert!(r.status.is_success(), "{:?}", r.json);
    assert_eq!(texts(&alex.get(LIST).await?), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_preparation_the_reader_cannot_see_is_one_that_does_not_exist() -> R {
    let env = Env::new(true).await?;
    sam_reads_records(&env).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let open = appointment(&mut alex, json!({"prep": "Open question?"})).await?;
    let hidden = appointment(
        &mut alex,
        json!({"prep": "Private question?", "sensitivity": ["mental_health"]}),
    )
    .await?;
    // the sheet lists what the care plans card shows this reader, no more and no less
    let card = sam.get("/api/profiles/alex/appointments").await?;
    let ids: Vec<&Value> = card.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| &a["id"])
        .collect();
    assert_eq!(ids, [&json!(open)]);
    assert_eq!(texts(&sam.get(LIST).await?), ["Open question?"]);
    assert_eq!(listed(&alex.get(LIST).await?).len(), 2);

    let missing = Uuid::new_v4();
    let filtered = sam.get(&format!("{LIST}?appointment_id={hidden}")).await?;
    let nowhere = sam.get(&format!("{LIST}?appointment_id={missing}")).await?;
    assert_eq!((filtered.status, &filtered.bytes), (nowhere.status, &nowhere.bytes));
    assert_eq!(filtered.status, 200);

    let before = env.scalar_i64(ROWS).await?;
    let open = format!("appointment:{open}:1");
    let hidden = format!("appointment:{hidden}:1");
    for path in [PREVIEW, PDF] {
        let want = sam
            .post(path, &json!({"ids": [format!("appointment:{missing}:1")]}))
            .await?;
        assert_eq!(
            (want.status.as_u16(), want.code()),
            (404, "visit_questions_unavailable")
        );
        for ids in [json!([hidden]), json!([open, hidden])] {
            let r = sam.post(path, &json!({"ids": ids})).await?;
            assert_eq!((r.status, &r.bytes), (want.status, &want.bytes), "{path} {ids}");
        }
    }
    assert_eq!(env.scalar_i64(ROWS).await?, before, "a refusal wrote an audit row");
    // controls: Sam prints the open one, Alex the sensitive one
    for path in [PREVIEW, PDF] {
        let r = sam.post(path, &json!({"ids": [open]})).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
        let r = alex.post(path, &json!({"ids": [hidden]})).await?;
        assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    }
    Ok(())
}

#[tokio::test]
async fn list_marks_go_from_the_list_the_preview_and_the_paper_alike() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let prep = "# Labs\n1. First?\n2) Second?\n- [ ] Third?\n- [x] Fourth?\n1.5 mg?\n2026-11-02 result?";
    let want = [
        "First?",
        "Second?",
        "Third?",
        "Fourth?",
        "1.5 mg?",
        "2026-11-02 result?",
    ];
    let id = appointment(&mut alex, json!({"prep": prep})).await?;
    note(&mut alex, "alex", prep, json!({"appointment_id": id})).await?;
    let all = listed(&alex.get(LIST).await?);
    let twice = [want, want].concat();
    assert_eq!(all.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), twice);
    let ids: Vec<&String> = all.iter().map(|(id, _)| id).collect();
    let body = json!({"ids": ids, "lang": "en"});
    let preview = alex.post(PREVIEW, &body).await?;
    assert_eq!(preview.json["questions"], json!(twice), "{:?}", preview.json);
    let pdf = alex.post(PDF, &body).await?;
    assert_eq!(paper(&preview.json, &pdf.bytes), shown(&preview.json));
    // the heading's own id names no question
    let r = alex
        .post(PREVIEW, &json!({"ids": [format!("appointment:{id}:1")]}))
        .await?;
    assert_eq!((r.status.as_u16(), r.code()), (404, "visit_questions_unavailable"));
    Ok(())
}

#[tokio::test]
async fn the_doctor_summary_stays_byte_for_byte_the_same() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut before = Vec::new();
    for round in 0..2 {
        for lang in ["en", "es"] {
            let body = json!({"lang": lang, "specialty": "gp", "as_of": "2026-11-07"});
            let r = alex.post("/api/profiles/alex/summary.pdf", &body).await?;
            assert_eq!(r.status, 200, "{:?}", r.json);
            assert!(r.bytes.starts_with(b"%PDF-"));
            if round == 0 {
                before.push(r.bytes);
            } else {
                let i = usize::from(lang == "es");
                assert!(r.bytes == before[i], "{lang}: the summary changed");
            }
        }
        if round == 0 {
            // questions written, dated before the summary's day, previewed and printed
            let id = note(
                &mut alex,
                "alex",
                "Synthetic question?",
                json!({"effective_at": "2026-11-02T09:00:00Z"}),
            )
            .await?;
            for path in [PREVIEW, PDF] {
                let r = alex.post(path, &json!({"ids": [format!("note:{id}:1")]})).await?;
                assert_eq!(r.status, 200, "{path}: {:?}", r.json);
            }
        }
    }
    Ok(())
}

/// The audit rows of one route, in order: who read what, where from and how much, as the log keeps it.
async fn audited(env: &Env, tool: &str) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object('actor', actor_id, 'profile', profile_id, 'via', via, 'action', action, \
         'type', resource_type, 'ids', resource_ids, 'sources', src_ids, 'args', args_summary, 'rows', rows_out) \
         from audit_event where tool = $1 order by id",
    )
    .bind(tool)
    .fetch_all(env.pool())
    .await?)
}

/// What the log keeps of Alex's read of one note with two questions.
async fn read_of(env: &Env, note: &str, args: &str) -> anyhow::Result<Value> {
    let source: String = sqlx::query_scalar("select src_id from note where id = $1::text::uuid")
        .bind(note)
        .fetch_one(env.pool())
        .await?;
    Ok(json!({
        "actor": env.user("alex"), "profile": env.profile("alex"), "via": "ui", "action": "read",
        "type": "visit_questions", "ids": [format!("note:{note}")], "sources": [source], "args": args, "rows": 2,
    }))
}

const TWO_SECRETS: &str = "First secret words?\nSecond secret words?";
const TOLD: &str = "select count(*) from audit_event e where e::text like '%secret words%'";

#[tokio::test]
async fn reading_the_list_writes_one_audit_row_without_the_words() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let id = note(&mut alex, "alex", TWO_SECRETS, json!({})).await?;
    let route = "GET /api/profiles/{p}/visit-questions";
    assert_eq!(audited(&env, route).await?, Vec::<Value>::new());
    assert_eq!(listed(&alex.get(LIST).await?).len(), 2);
    assert_eq!(
        audited(&env, route).await?,
        [read_of(&env, &id, "questions=2").await?],
        "the row of one read"
    );
    assert_eq!(env.scalar_i64(TOLD).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_preview_writes_one_audit_row_without_the_words() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let id = note(&mut alex, "alex", TWO_SECRETS, json!({})).await?;
    let body = json!({"ids": [format!("note:{id}:1"), format!("note:{id}:2")], "lang": "en"});
    let preview = alex.post(PREVIEW, &body).await?;
    assert_eq!(preview.status, 200, "{:?}", preview.json);
    assert_eq!(
        audited(&env, "POST /api/profiles/{p}/visit-questions/preview").await?,
        [read_of(&env, &id, "lang=en;questions=2;pages=1").await?],
        "the row of one preview"
    );
    assert_eq!(env.scalar_i64(TOLD).await?, 0);
    Ok(())
}

/// The list holds the words of the questions, so no browser or proxy may keep it.
#[tokio::test]
async fn the_list_is_not_stored_by_a_browser() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    note(&mut alex, "alex", "Synthetic question?", json!({})).await?;
    let r = alex.get(LIST).await?;
    assert_eq!(listed(&r).len(), 1);
    assert_eq!(r.header("cache-control"), "no-store");
    Ok(())
}
