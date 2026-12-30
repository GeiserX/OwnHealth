//! `GET /api/profiles/{p}/summary/{print}/check`: may a doctor summary printed earlier hold an old
//! value? Made-up values only.

#[path = "auth_support.rs"]
mod support;

use axum::http::StatusCode;
use ownhealth_core::observations::{
    CommitOptions, ObservationIn, commit_observation, retract_observation, supersede_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, retract_record, supersede_record};
use ownhealth_genome::synthetic;
use ownhealth_ingest_pdf::textcheck::assert_text_layer;
use serde_json::{Value, json};
use support::{Client, Env};
use uuid::Uuid;

type R = anyhow::Result<()>;

/// One printed sheet: its text and the reference the page keeps.
struct Sheet {
    text: String,
    print: String,
}

async fn print(who: &mut Client, slug: &str) -> anyhow::Result<Sheet> {
    let body = json!({"lang": "en", "specialty": "cardiology"});
    let r = who.post(&format!("/api/profiles/{slug}/summary.pdf"), &body).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let print = r.header("x-ownhealth-summary");
    assert!(!print.is_empty(), "a print names its reference");
    Ok(Sheet {
        text: assert_text_layer(&r.bytes, |_| Ok(())).join("\n"),
        print,
    })
}

async fn outdated(who: &mut Client, slug: &str, sheet: &Sheet) -> anyhow::Result<bool> {
    let r = who
        .get(&format!("/api/profiles/{slug}/summary/{}/check", sheet.print))
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let answer = r.json["may_be_outdated"].as_bool();
    assert_eq!(
        r.json,
        json!({"may_be_outdated": answer}),
        "one yes or no, nothing else"
    );
    answer.ok_or_else(|| anyhow::anyhow!("no answer: {:?}", r.json))
}

/// Add an allergy by hand. Returns its id.
async fn add(who: &mut Client, substance: &str) -> anyhow::Result<String> {
    let r = who
        .post(
            "/api/profiles/alex/records/allergy",
            &json!({"substance": substance, "criticality": "high"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    Ok(r.json["id"].as_str().unwrap_or_default().to_string())
}

async fn correct(who: &mut Client, id: &str, body: Value) -> anyhow::Result<String> {
    let r = who
        .post(&format!("/api/profiles/alex/records/allergy/{id}/correct"), &body)
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    Ok(r.json["id"].as_str().unwrap_or_default().to_string())
}

#[tokio::test]
async fn a_correction_marks_only_the_summary_that_prints_the_value() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    add(&mut alex, "Synthetic latex").await?;
    let without = print(&mut alex, "alex").await?;
    let id = add(&mut alex, "Synthetic pollen").await?;
    let with = print(&mut alex, "alex").await?;
    assert!(without.text.contains("Synthetic latex") && !without.text.contains("Synthetic pollen"));
    assert!(with.text.contains("Synthetic latex") && with.text.contains("Synthetic pollen"));
    assert!(!outdated(&mut alex, "alex", &with).await?, "nothing was corrected yet");
    // the record added after the first sheet is new, not a correction of it
    assert!(!outdated(&mut alex, "alex", &without).await?);

    let id = correct(
        &mut alex,
        &id,
        json!({"substance": "Synthetic birch", "criticality": "low", "reason": "typing error"}),
    )
    .await?;
    assert!(outdated(&mut alex, "alex", &with).await?);
    assert!(!outdated(&mut alex, "alex", &without).await?);

    // the summary made again shows the new value and has no warning, until that value changes too
    let again = print(&mut alex, "alex").await?;
    assert!(again.text.contains("Synthetic birch") && !again.text.contains("Synthetic pollen"));
    assert!(!outdated(&mut alex, "alex", &again).await?);
    let r = alex
        .post(
            &format!("/api/profiles/alex/records/allergy/{id}/retract"),
            &json!({"reason": "entered in error"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert!(outdated(&mut alex, "alex", &again).await?, "a withdrawn value counts");
    assert!(outdated(&mut alex, "alex", &with).await?);
    assert!(!outdated(&mut alex, "alex", &without).await?);
    Ok(())
}

#[tokio::test]
async fn only_the_person_who_made_it_can_ask_and_only_on_that_profile() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let sheet = print(&mut alex, "alex").await?;
    let unknown = async |who: &mut Client, slug: &str, print: &str| -> R {
        let r = who.get(&format!("/api/profiles/{slug}/summary/{print}/check")).await?;
        assert_eq!(
            (r.status, r.code()),
            (StatusCode::NOT_FOUND, "unknown"),
            "{slug} {print}"
        );
        assert_eq!(r.json["detail"]["message"], "Unknown summary.", "{slug} {print}");
        Ok(())
    };
    // Sam reads the summary of Alex's profile, yet did not make this one
    unknown(&mut sam, "alex", &sheet.print).await?;
    // Alex reads Lucía's profile, yet this print is of another one
    unknown(&mut alex, "lucia", &sheet.print).await?;
    for bad in ["0", "999999999", "x", "1-x"] {
        unknown(&mut alex, "alex", bad).await?;
    }
    // another audit row of the same person on the same profile is not a print
    let r = alex.get("/api/profiles/alex/status").await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    let read: i64 = sqlx::query_scalar(
        "select max(id) from audit_event where actor_id = $1 and profile_id = $2 and action = 'read'",
    )
    .bind(env.user("alex"))
    .bind(env.profile("alex"))
    .fetch_one(env.pool())
    .await?;
    unknown(&mut alex, "alex", &read.to_string()).await?;

    // the control: Alex's own print answers, with no fresh step-up, while a new print needs one
    let mut later = env.stale(env.user("alex")).await?;
    assert!(!outdated(&mut later, "alex", &sheet).await?);
    let r = later.post("/api/profiles/alex/summary.pdf", &json!({})).await?;
    assert_eq!(r.code(), "step_up_required", "{:?}", r.json);
    Ok(())
}

#[tokio::test]
async fn a_check_leaves_one_read_row_that_names_no_source() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    add(&mut alex, "Synthetic latex").await?;
    let sheet = print(&mut alex, "alex").await?;
    let exports = "select count(*) from audit_event where action = 'export'";
    let before = env.scalar_i64(exports).await?;
    assert_eq!(before, 1);
    outdated(&mut alex, "alex", &sheet).await?;
    assert_eq!(env.scalar_i64(exports).await?, before, "a check is no export");
    type Row = (String, Option<Vec<String>>, Option<Vec<String>>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "select action, src_ids, resource_ids, args_summary from audit_event \
         where tool = 'GET /api/profiles/{p}/summary/{print}/check'",
    )
    .fetch_all(env.pool())
    .await?;
    assert_eq!(rows, [("read".to_string(), None, None, None)]);
    Ok(())
}

async fn sam_reads(env: &Env, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(env.user("sam"))
        .bind(env.profile("alex"))
        .bind(categories)
        .execute(env.pool())
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_source_the_reader_can_no_longer_open_says_nothing() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let id = add(&mut alex, "Synthetic pollen").await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let sheet = print(&mut sam, "alex").await?;
    assert!(sheet.text.contains("Synthetic pollen"));
    correct(
        &mut alex,
        &id,
        json!({"substance": "Synthetic birch", "reason": "typing error"}),
    )
    .await?;
    assert!(outdated(&mut sam, "alex", &sheet).await?);
    sam_reads(&env, &["read:summary"]).await?;
    assert!(
        !outdated(&mut sam, "alex", &sheet).await?,
        "the records are closed to Sam"
    );
    sam_reads(&env, &["read:records"]).await?;
    let r = sam
        .get(&format!("/api/profiles/alex/summary/{}/check", sheet.print))
        .await?;
    assert_eq!(
        (r.status, r.code()),
        (StatusCode::FORBIDDEN, "insufficient_scope"),
        "{:?}",
        r.json
    );
    Ok(())
}

#[tokio::test]
async fn a_correction_the_reader_cannot_open_says_nothing() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let id = add(&mut alex, "Synthetic pollen").await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let (own, his) = (print(&mut alex, "alex").await?, print(&mut sam, "alex").await?);
    assert!(own.text.contains("Synthetic pollen") && his.text.contains("Synthetic pollen"));
    let newer = correct(
        &mut alex,
        &id,
        json!({"substance": "Synthetic birch", "sensitivity": ["mental_health"], "reason": "typing error"}),
    )
    .await?;
    assert!(
        outdated(&mut alex, "alex", &own).await?,
        "the owner opens the new version"
    );
    assert!(
        !outdated(&mut sam, "alex", &his).await?,
        "the new version is closed to Sam"
    );
    let r = alex
        .post(
            &format!("/api/profiles/alex/records/allergy/{newer}/retract"),
            &json!({"reason": "Synthetic mistake"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert!(
        outdated(&mut alex, "alex", &own).await?,
        "the owner opens the withdrawn version"
    );
    assert!(
        !outdated(&mut sam, "alex", &his).await?,
        "that the closed version was withdrawn stays closed too"
    );
    Ok(())
}

/// Allergies of Alex that share one source, as the records of one imported file do.
struct Shared<'a> {
    env: &'a Env,
    src: String,
    ids: Vec<Uuid>,
}

impl<'a> Shared<'a> {
    async fn add(env: &'a Env, substances: &[&str]) -> anyhow::Result<Shared<'a>> {
        let mut c = env.pool().acquire().await?;
        let mut shared = Shared {
            env,
            src: String::new(),
            ids: Vec::new(),
        };
        shared.src = create_src(&mut c, &shared.by_hand()).await?;
        let src = SrcRef::Id(shared.src.clone());
        for substance in substances {
            let record = shared.allergy(json!({"substance": substance}))?;
            let made = add_record(&mut c, &record, &src, RecordOptions::new("person")).await?;
            shared.ids.push(made.id);
        }
        Ok(shared)
    }

    fn by_hand(&self) -> SrcIn {
        SrcIn {
            profile_id: Some(self.env.profile("alex")),
            ..SrcIn::manual(Some(self.env.user("alex")))
        }
    }

    fn allergy(&self, mut body: Value) -> anyhow::Result<RecordIn> {
        body["profile_id"] = json!(self.env.profile("alex"));
        Ok(RecordIn::from_json("allergy", body)?)
    }

    /// The new version has a source of its own.
    async fn correct(&self, at: usize, body: Value) -> R {
        let mut c = self.env.pool().acquire().await?;
        let (record, src) = (self.allergy(body)?, SrcRef::New(self.by_hand()));
        supersede_record(&mut c, self.ids[at], &record, &src, "person", "typing error").await?;
        Ok(())
    }

    /// The new version cites `src`, and the next change is one of that version. Returns its source.
    async fn replace(&mut self, at: usize, body: Value, src: SrcRef) -> anyhow::Result<String> {
        let mut c = self.env.pool().acquire().await?;
        let record = self.allergy(body)?;
        let made = supersede_record(&mut c, self.ids[at], &record, &src, "person", "read again").await?;
        self.ids[at] = made.id;
        Ok(made.src_id)
    }

    async fn withdraw(&self, at: usize) -> R {
        let mut c = self.env.pool().acquire().await?;
        Ok(retract_record(&mut c, "allergy", self.ids[at], "entered in error").await?)
    }
}

/// Two records can share one source. When one of them was corrected before the print, the source is
/// already a corrected one: that is no news, and a correction of the other record is.
#[tokio::test]
async fn a_source_corrected_before_the_print_counts_only_when_it_changes_again() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex"]).await?;
    shared.correct(0, json!({"substance": "Synthetic birch"})).await?;

    let sheet = print(&mut alex, "alex").await?;
    assert!(sheet.text.contains("Synthetic birch") && sheet.text.contains("Synthetic latex"));
    assert!(sheet.print.contains('-'), "the print notes the source: {}", sheet.print);
    assert!(!outdated(&mut alex, "alex", &sheet).await?);
    shared.correct(1, json!({"substance": "Synthetic nickel"})).await?;
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    let again = print(&mut alex, "alex").await?;
    assert!(!outdated(&mut alex, "alex", &again).await?);
    Ok(())
}

/// The source stays "corrected" with the same new version, yet the printed record was withdrawn.
#[tokio::test]
async fn a_withdrawal_counts_when_another_record_of_the_source_was_corrected_before_the_print() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    add(&mut alex, "Synthetic nickel").await?;
    let without = print(&mut alex, "alex").await?;
    let shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex"]).await?;
    shared.correct(0, json!({"substance": "Synthetic birch"})).await?;
    let sheet = print(&mut alex, "alex").await?;
    assert!(sheet.text.contains("Synthetic birch") && sheet.text.contains("Synthetic latex"));
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "nothing changed since the print"
    );

    shared.withdraw(1).await?;
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    assert!(
        !outdated(&mut alex, "alex", &without).await?,
        "that sheet does not print it"
    );
    let again = print(&mut alex, "alex").await?;
    assert!(!again.text.contains("Synthetic latex"));
    assert!(!outdated(&mut alex, "alex", &again).await?);
    Ok(())
}

/// The source stays "withdrawn", yet the withdrawal of the printed record is a new one.
#[tokio::test]
async fn a_withdrawal_counts_when_another_record_of_the_source_was_withdrawn_before_the_print() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    add(&mut alex, "Synthetic nickel").await?;
    let without = print(&mut alex, "alex").await?;
    let shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex"]).await?;
    shared.withdraw(0).await?;
    let sheet = print(&mut alex, "alex").await?;
    assert!(!sheet.text.contains("Synthetic pollen") && sheet.text.contains("Synthetic latex"));
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "nothing changed since the print"
    );

    shared.withdraw(1).await?;
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    assert!(
        !outdated(&mut alex, "alex", &without).await?,
        "that sheet does not print it"
    );
    let again = print(&mut alex, "alex").await?;
    assert!(!again.text.contains("Synthetic latex"));
    assert!(!outdated(&mut alex, "alex", &again).await?);
    Ok(())
}

/// The new version keeps the printed source, as a result that is read again does. The source opens the
/// value in use, and the sheet still shows the old one.
#[tokio::test]
async fn a_new_version_that_keeps_the_printed_source_counts() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut shared = Shared::add(&env, &["Synthetic pollen"]).await?;
    let sheet = print(&mut alex, "alex").await?;
    assert!(sheet.text.contains("Synthetic pollen"));
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "nothing changed since the print"
    );

    let same = SrcRef::Id(shared.src.clone());
    shared
        .replace(0, json!({"substance": "Synthetic birch"}), same.clone())
        .await?;
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    let again = print(&mut alex, "alex").await?;
    assert!(again.text.contains("Synthetic birch") && !again.text.contains("Synthetic pollen"));
    assert!(
        !outdated(&mut alex, "alex", &again).await?,
        "that change came before this print"
    );
    shared.replace(0, json!({"substance": "Synthetic oak"}), same).await?;
    assert!(
        outdated(&mut alex, "alex", &again).await?,
        "the source is still the same"
    );
    Ok(())
}

/// A record was corrected before the print, and corrected again after it with the source of the first
/// correction.
#[tokio::test]
async fn a_second_correction_with_the_source_of_the_first_counts() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex"]).await?;
    let new = SrcRef::New(shared.by_hand());
    let second = shared.replace(0, json!({"substance": "Synthetic birch"}), new).await?;
    assert_ne!(second, shared.src);
    let sheet = print(&mut alex, "alex").await?;
    assert!(sheet.text.contains("Synthetic birch") && sheet.text.contains("Synthetic latex"));
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "nothing changed since the print"
    );

    let kept = shared
        .replace(0, json!({"substance": "Synthetic oak"}), SrcRef::Id(second.clone()))
        .await?;
    assert_eq!(kept, second);
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    let again = print(&mut alex, "alex").await?;
    assert!(again.text.contains("Synthetic oak") && !again.text.contains("Synthetic birch"));
    assert!(!outdated(&mut alex, "alex", &again).await?);
    Ok(())
}

/// A version that keeps its source closes that source when the reader may not open the version.
#[tokio::test]
async fn a_closed_version_that_keeps_its_source_says_nothing() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let mut one = Shared::add(&env, &["Synthetic pollen"]).await?;
    let mut two = Shared::add(&env, &["Synthetic latex", "Synthetic nickel"]).await?;
    let new = SrcRef::New(two.by_hand());
    let second = two.replace(0, json!({"substance": "Synthetic birch"}), new).await?;
    let private = |substance: &str| json!({"substance": substance, "sensitivity": ["mental_health"]});

    // the printed source is kept
    let (own, his) = (print(&mut alex, "alex").await?, print(&mut sam, "alex").await?);
    assert!(his.text.contains("Synthetic pollen") && his.text.contains("Synthetic birch"));
    let same = SrcRef::Id(one.src.clone());
    one.replace(0, private("Synthetic oak"), same).await?;
    assert!(outdated(&mut alex, "alex", &own).await?, "the owner opens it");
    assert!(!outdated(&mut sam, "alex", &his).await?, "it is closed to Sam");

    // the source of a correction from before the print is kept
    let own = print(&mut alex, "alex").await?;
    two.replace(0, private("Synthetic hazel"), SrcRef::Id(second)).await?;
    assert!(outdated(&mut alex, "alex", &own).await?, "the owner opens this one too");
    assert!(
        !outdated(&mut sam, "alex", &his).await?,
        "this one is closed to Sam too"
    );

    // the control: the same sheet still answers for what Sam opens
    two.withdraw(1).await?;
    assert!(outdated(&mut sam, "alex", &his).await?);
    Ok(())
}

/// Each record of a shared source is judged by itself: a closed new version tells nothing and hides no
/// open one, and a new version that becomes closed after the print is no change.
#[tokio::test]
async fn a_closed_correction_neither_tells_nor_hides_another_one_of_the_same_source() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex", "Synthetic nickel"]).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let (own, his) = (print(&mut alex, "alex").await?, print(&mut sam, "alex").await?);
    assert!(his.text.contains("Synthetic pollen") && his.text.contains("Synthetic nickel"));

    shared
        .correct(
            0,
            json!({"substance": "Synthetic birch", "sensitivity": ["mental_health"]}),
        )
        .await?;
    assert!(
        outdated(&mut alex, "alex", &own).await?,
        "the owner opens the new version"
    );
    assert!(!outdated(&mut sam, "alex", &his).await?, "it is closed to Sam");
    shared.withdraw(1).await?;
    assert!(outdated(&mut sam, "alex", &his).await?, "this one is open to Sam");

    sam_reads(&env, &["read:summary", "read:records", "read:sensitive"]).await?;
    let wide = print(&mut sam, "alex").await?;
    assert!(wide.text.contains("Synthetic nickel"));
    assert!(!outdated(&mut sam, "alex", &wide).await?);
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    assert!(!outdated(&mut sam, "alex", &wide).await?, "less access is no change");
    // the control: the same sheet still answers for what Sam opens
    shared.withdraw(2).await?;
    assert!(outdated(&mut sam, "alex", &wide).await?);
    Ok(())
}

/// What a reader learns about a record does not depend on another record of its source that is closed to
/// them: there is none, it was closed before the print, or it is closed after it.
#[tokio::test]
async fn a_closed_neighbour_changes_no_answer_about_another_record() -> R {
    for closed in ["never", "before the print", "after the print"] {
        let env = Env::new(true).await?;
        let mut sam = env.as_user(env.user("sam")).await?;
        sam_reads(&env, &["read:summary", "read:records"]).await?;
        let shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex", "Synthetic nickel"]).await?;
        let private = json!({"substance": "Synthetic birch", "sensitivity": ["mental_health"]});

        if closed == "before the print" {
            shared.correct(0, private.clone()).await?;
        }
        let his = print(&mut sam, "alex").await?;
        assert!(his.text.contains("Synthetic latex") && his.text.contains("Synthetic nickel"));
        if closed == "after the print" {
            shared.correct(0, private).await?;
        }
        assert!(
            !outdated(&mut sam, "alex", &his).await?,
            "closed {closed}: nothing that Sam reads changed"
        );

        shared.withdraw(1).await?;
        assert!(
            outdated(&mut sam, "alex", &his).await?,
            "closed {closed}: a withdrawal counts"
        );
        let again = print(&mut sam, "alex").await?;
        assert!(!again.text.contains("Synthetic latex") && again.text.contains("Synthetic nickel"));
        assert!(
            !outdated(&mut sam, "alex", &again).await?,
            "closed {closed}: that withdrawal came before this print"
        );
        shared.correct(2, json!({"substance": "Synthetic cobalt"})).await?;
        assert!(
            outdated(&mut sam, "alex", &again).await?,
            "closed {closed}: a correction counts"
        );
    }
    Ok(())
}

/// A label that another record gets and loses again is no change for a sheet made before, between or
/// after, and each of them still answers for the record it prints.
#[tokio::test]
async fn a_label_put_on_a_neighbour_and_taken_off_is_no_change() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let mut shared = Shared::add(&env, &["Synthetic pollen", "Synthetic nickel"]).await?;
    let private = json!({"substance": "Synthetic birch", "sensitivity": ["mental_health"]});

    let mut sheets = vec![print(&mut sam, "alex").await?];
    for body in [private, json!({"substance": "Synthetic birch"})] {
        let new = SrcRef::New(shared.by_hand());
        shared.replace(0, body, new).await?;
        for sheet in &sheets {
            assert!(!outdated(&mut sam, "alex", sheet).await?);
        }
        sheets.push(print(&mut sam, "alex").await?);
    }
    assert!(!sheets[1].text.contains("Synthetic birch") && sheets[2].text.contains("Synthetic birch"));
    assert!(!outdated(&mut sam, "alex", &sheets[2]).await?);
    shared.withdraw(1).await?;
    for sheet in &sheets {
        assert!(sheet.text.contains("Synthetic nickel"));
        assert!(outdated(&mut sam, "alex", sheet).await?);
    }
    Ok(())
}

/// The new version cites a source that also holds a closed record. The reader opens the new version.
#[tokio::test]
async fn a_correction_counts_when_its_source_also_holds_a_closed_record() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let mut one = Shared::add(&env, &["Synthetic pollen"]).await?;
    let two = Shared::add(&env, &["Synthetic latex"]).await?;
    let his = print(&mut sam, "alex").await?;
    assert!(his.text.contains("Synthetic pollen"));
    two.correct(
        0,
        json!({"substance": "Synthetic oak", "sensitivity": ["mental_health"]}),
    )
    .await?;
    assert!(!outdated(&mut sam, "alex", &his).await?, "that one is closed to Sam");
    one.replace(0, json!({"substance": "Synthetic birch"}), SrcRef::Id(two.src.clone()))
        .await?;
    assert!(outdated(&mut sam, "alex", &his).await?);
    Ok(())
}

/// The results and the allergies of one file share its source, and each needs the scope of its own.
#[tokio::test]
async fn a_result_beside_a_closed_one_counts_for_who_reads_results() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let shared = Shared::add(&env, &["Synthetic nickel"]).await?;
    let result = |value: &str, day: &str, labels: &[&str]| {
        ObservationIn::from_json(json!({
            "profile_id": env.profile("alex"), "printed_name": "Glucose", "printed_value": value,
            "printed_unit": "mg/dL", "value_num": value, "loinc": "2345-7", "alias_group": "glucose", "unit_ucum": "mg/dL",
            "value_canonical": value, "unit_canonical": "mg/dL", "derivation_version": "test",
            "effective_at": format!("{day}T08:00:00+00:00"), "sensitivity": labels,
        }))
    };
    let src = SrcRef::Id(shared.src.clone());
    let mut c = env.pool().acquire().await?;
    let mut ids = Vec::new();
    for (value, day) in [("87", "2026-09-14"), ("88", "2026-09-15")] {
        let made = commit_observation(&mut c, &result(value, day, &[])?, &src, CommitOptions::new("person")).await?;
        ids.push(made.id);
    }
    sam_reads(&env, &["read:summary", "read:records", "read:labs"]).await?;
    let his = print(&mut sam, "alex").await?;
    assert!(his.text.contains("Synthetic nickel"));
    assert!(
        his.text.contains("87 mg/dL") || his.text.contains("88 mg/dL"),
        "{}",
        his.text
    );

    let private = result("89", "2026-09-14", &["mental_health"])?;
    let new = SrcRef::New(shared.by_hand());
    supersede_observation(&mut c, ids[0], &private, &new, "person", "typing error", None).await?;
    assert!(!outdated(&mut sam, "alex", &his).await?, "that one is closed to Sam");
    retract_observation(&mut c, ids[1], "entered in error").await?;
    assert!(outdated(&mut sam, "alex", &his).await?, "this one is open to Sam");

    sam_reads(&env, &["read:summary", "read:records"]).await?;
    assert!(!outdated(&mut sam, "alex", &his).await?, "a result needs read:labs");
    shared.withdraw(0).await?;
    assert!(outdated(&mut sam, "alex", &his).await?, "an allergy does not");
    Ok(())
}

/// Only the records on the sheet count: another one of the same source does not, though it was corrected
/// after the print.
#[tokio::test]
async fn a_record_that_was_not_printed_says_nothing_though_it_shares_a_printed_source() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut shared = Shared::add(&env, &["Synthetic pollen", "Synthetic latex"]).await?;
    let same = SrcRef::Id(shared.src.clone());
    let over = json!({"substance": "Synthetic pollen", "clinical_status": "resolved"});
    shared.replace(0, over, same).await?;
    let sheet = print(&mut alex, "alex").await?;
    assert!(!sheet.text.contains("Synthetic pollen") && sheet.text.contains("Synthetic latex"));
    let kept: Vec<String> = sqlx::query_scalar("select resource_ids[2:] from audit_event where action = 'export'")
        .fetch_one(env.pool())
        .await?;
    assert!(kept.contains(&format!("{}/{}", shared.src, shared.ids[1])), "{kept:?}");
    assert!(
        !kept.iter().any(|id| id.contains(&shared.ids[0].to_string())),
        "{kept:?}"
    );

    shared
        .correct(
            0,
            json!({"substance": "Synthetic birch", "clinical_status": "resolved"}),
        )
        .await?;
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "that one is not on the sheet"
    );
    // a print from before the records were kept: every record of the source counts
    let older = "update audit_event set resource_ids = resource_ids[1:1] where action = 'export'";
    let mut tx = env.pool().begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query(older).execute(&mut *tx).await?;
    tx.commit().await?;
    assert!(outdated(&mut alex, "alex", &sheet).await?);

    let again = print(&mut alex, "alex").await?;
    shared.correct(1, json!({"substance": "Synthetic nickel"})).await?;
    assert!(outdated(&mut alex, "alex", &again).await?, "the printed one");
    Ok(())
}

/// The stored row of a print keeps the records on the sheet for the check. The activity log names none of them,
/// neither to who manages the profile nor to who made the print.
#[tokio::test]
async fn the_activity_log_names_no_record_of_a_print() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let shared = Shared::add(&env, &["Synthetic pollen"]).await?;
    let hers = print(&mut alex, "alex").await?;
    let his = print(&mut sam, "alex").await?;
    let stored: Vec<Vec<String>> =
        sqlx::query_scalar("select resource_ids from audit_event where action = 'export' order by id")
            .fetch_all(env.pool())
            .await?;
    let record = format!("{}/{}", shared.src, shared.ids[0]);
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|ids| ids.contains(&record)), "{stored:?}");

    for (who, prints) in [(&mut alex, vec![&stored[1], &stored[0]]), (&mut sam, vec![&stored[1]])] {
        let r = who.get("/api/audit?profile=alex").await?;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
        let items = r.json["items"].as_array().cloned().unwrap_or_default();
        let told: Vec<&Value> = items
            .iter()
            .filter(|row| row["action"] == "export")
            .map(|row| &row["resource_ids"])
            .collect();
        let states: Vec<Value> = prints.iter().map(|ids| json!([ids[0]])).collect();
        assert_eq!(told, states.iter().collect::<Vec<_>>());
    }

    shared.correct(0, json!({"substance": "Synthetic birch"})).await?;
    assert!(outdated(&mut alex, "alex", &hers).await?);
    assert!(outdated(&mut sam, "alex", &his).await?);
    Ok(())
}

/// A source whose document was deleted opens nothing, also for a record that would be open by itself: not
/// when it is the source of the newer version, and not when it is the printed one.
#[tokio::test]
async fn a_source_without_its_document_says_nothing() -> R {
    let env = Env::new(true).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    sam_reads(&env, &["read:summary", "read:records"]).await?;
    let mut corrected = Shared::add(&env, &["Synthetic pollen"]).await?;
    let withdrawn = Shared::add(&env, &["Synthetic nickel"]).await?;
    let his = print(&mut sam, "alex").await?;
    assert!(his.text.contains("Synthetic pollen") && his.text.contains("Synthetic nickel"));
    let detach = "update src set document_detached = true where id = $1";

    let new = SrcRef::New(corrected.by_hand());
    let newest = corrected
        .replace(0, json!({"substance": "Synthetic birch"}), new)
        .await?;
    assert!(outdated(&mut sam, "alex", &his).await?);
    sqlx::query(detach).bind(&newest).execute(env.pool()).await?;
    assert!(
        !outdated(&mut sam, "alex", &his).await?,
        "the source of the newer version"
    );

    withdrawn.withdraw(0).await?;
    assert!(outdated(&mut sam, "alex", &his).await?);
    sqlx::query(detach).bind(&withdrawn.src).execute(env.pool()).await?;
    assert!(!outdated(&mut sam, "alex", &his).await?, "the printed source");
    Ok(())
}

/// A withdrawn genome finding keeps its row as imported, so only the withdrawal tells.
#[tokio::test]
async fn a_withdrawn_genome_finding_counts_until_it_is_restored() -> R {
    let env = Env::new(true).await?;
    let facts = synthetic::alex_facts();
    let mut c = env.pool().acquire().await?;
    let raw = synthetic::alex_raw_files()?;
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (seeded, attached) = synthetic::with_files(&facts, &env.rt.blobs, owner, &raw)?;
    synthetic::seed_genome(
        &mut c,
        &env.rt.blobs,
        env.fam().household_id,
        env.profile("alex"),
        &seeded,
        &attached,
        "genome-facts.json",
        None,
    )
    .await?;
    let finding = facts["facts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["gene"] == "CYP2C19")
        .and_then(|f| f["id"].as_str())
        .ok_or_else(|| anyhow::anyhow!("the synthetic genome has a CYP2C19 finding"))?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let sheet = print(&mut alex, "alex").await?;
    assert!(sheet.text.contains("CYP2C19"), "{}", sheet.text);
    assert!(!outdated(&mut alex, "alex", &sheet).await?);
    let path = format!("/api/profiles/alex/genome/findings/{finding}");
    let r = alex
        .post(
            &format!("{path}/withdraw"),
            &json!({"reason": "a clinical test did not confirm it"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert!(outdated(&mut alex, "alex", &sheet).await?);
    let again = print(&mut alex, "alex").await?;
    assert!(!outdated(&mut alex, "alex", &again).await?);
    let restore = json!({"withdrawal_id": r.json["withdrawal_id"]});
    let r = alex.post(&format!("{path}/restore"), &restore).await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert!(
        !outdated(&mut alex, "alex", &sheet).await?,
        "the printed finding stands again"
    );
    Ok(())
}

/// Two files of a child hold the same finding, and the minor rule keeps the copy in the newer one back. The copy
/// that was printed counts when the finding is withdrawn, as for a child without the hidden copy.
#[tokio::test]
async fn a_withdrawn_finding_of_a_child_counts_beside_a_hidden_copy_of_it() -> R {
    for hidden_copy in [false, true] {
        let env = Env::new(true).await?;
        let mut facts = synthetic::lucia_facts();
        if let Some(all) = facts["facts"].as_array_mut() {
            all.retain(|f| f["gene"] == "TPMT");
        }
        // the label of the hidden copy may cite no site outside the sensitive genes, so neither copy cites one
        facts["facts"][0]["variants"] = json!([]);
        facts["facts"][0]["value"]["call_state"] = json!("alt");
        let finding = facts["facts"][0]["id"].as_str().unwrap_or_default().to_string();
        let mut files = vec![facts.clone()];
        if hidden_copy {
            facts["subject"]["sample_id"] = json!("LR-02");
            facts["facts"][0]["sensitivity"]["level"] = json!("adult_onset");
            files.push(facts);
        }
        let mut c = env.pool().acquire().await?;
        let (house, lucia) = (env.fam().household_id, env.profile("lucia"));
        for file in &files {
            synthetic::seed_genome(&mut c, &env.rt.blobs, house, lucia, file, &[], "g.json", None).await?;
        }
        let mut alex = env.as_user(env.user("alex")).await?;
        let sheet = print(&mut alex, "lucia").await?;
        assert!(sheet.text.contains("TPMT"), "{hidden_copy}: {}", sheet.text);
        assert!(!outdated(&mut alex, "lucia", &sheet).await?, "{hidden_copy}");
        let r = alex
            .post(
                &format!("/api/profiles/lucia/genome/findings/{finding}/withdraw"),
                &json!({"reason": "a clinical test did not confirm it"}),
            )
            .await?;
        assert_eq!(r.status, StatusCode::OK, "{hidden_copy}: {:?}", r.json);
        assert!(
            outdated(&mut alex, "lucia", &sheet).await?,
            "the printed finding was withdrawn, hidden copy: {hidden_copy}"
        );
    }
    Ok(())
}
