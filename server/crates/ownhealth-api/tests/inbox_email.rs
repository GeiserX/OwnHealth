//! Lane A (v0.2): email-in over REST (quarantine, release, senders, PDF passwords) and the ROADMAP
//! exit criterion end to end: a password-protected LabNorte report from an allowlisted sender, polled
//! from an IMAP server by the scheduler's `source.poll` job, unlocked, imported by `import.pdf` and in
//! the review queue in under two minutes. Synthetic data only.

#[path = "../../ownhealth-inbox/tests/email_support/fake_imap.rs"]
mod fake_imap;
#[path = "../../ownhealth-inbox/tests/email_support/mail.rs"]
mod mail;
#[path = "auth_support.rs"]
mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use fake_imap::{FakeImap, Mode};
use mail::{LAB, Mail, base64};
use ownhealth_core::Runtime;
use ownhealth_core::jobs::{JobContext, run_one};
use ownhealth_core::secrets::{self, SecretBox, SecretString};
use ownhealth_core::sources::{self, NewSource, SCHEDULER_SECONDS};
use ownhealth_inbox::email::{self, SenderRuleIn};
use serde_json::{Value, json};
use support::Env;
use uuid::Uuid;

type R = anyhow::Result<()>;

const IMAP_USER: &str = "salud.rivera";
const IMAP_PASS: &str = "app-pass-9Wd4-synthetic";
/// The receiving server of the shared injection fixture `inj-email-body.eml`.
const TRUSTED: &str = "mx.rivera.example";

async fn env() -> anyhow::Result<Env> {
    let mut env = Env::new(true).await?;
    env.settings.secrets_key = Some(base64(&[5u8; 32]));
    env.rt = Runtime::with_pool(env.settings.clone(), env.db.pool.clone())?;
    Ok(env)
}

fn sb(env: &Env) -> anyhow::Result<SecretBox> {
    Ok(SecretBox::from_settings(&env.settings)?)
}

/// A mailbox on `port` with LabNorte allowed for Alex.
async fn mailbox(env: &Env, port: u16) -> anyhow::Result<Uuid> {
    let mut c = env.pool().acquire().await?;
    let h = env.fam().household_id;
    let secret = secrets::store_secret(
        &mut c,
        &sb(env)?,
        h,
        "imap_password",
        None,
        &SecretString::new(IMAP_PASS),
    )
    .await?;
    let id = sources::create_source(
        &mut c,
        &NewSource {
            config: json!({"host": "127.0.0.1", "port": port, "tls": "none", "username": IMAP_USER,
                           "trusted_authserv_id": TRUSTED}),
            secret_id: Some(secret),
            poll_seconds: Some(email::DEFAULT_POLL_SECONDS),
            ..NewSource::new(h, "email", "Correo de salud")
        },
    )
    .await?;
    email::add_rule(
        &mut c,
        id,
        &SenderRuleIn {
            pattern: "labnorte.example".into(),
            profile_id: env.profile("alex"),
            doc_type_hint: None,
            trust_unauthenticated: false,
        },
        env.user("alex"),
    )
    .await?;
    Ok(id)
}

fn fixture(path: &str) -> anyhow::Result<Vec<u8>> {
    Ok(std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../fixtures")
            .join(path),
    )?)
}

fn job_ctx(env: &Env) -> JobContext {
    JobContext {
        pool: env.rt.pool.clone(),
        settings: Arc::clone(&env.rt.settings),
        blobs: env.rt.blobs.clone(),
        worker_id: "test".into(),
    }
}

/// Run queued jobs until none is left.
async fn drain(ctx: &JobContext) -> R {
    for _ in 0..50 {
        if run_one(ctx, "core", None).await?.is_none() {
            return Ok(());
        }
    }
    anyhow::bail!("the job queue did not drain in 50 runs")
}

async fn hold(env: &Env, source: Uuid, raw: &[u8]) -> anyhow::Result<Uuid> {
    let mut tx = env.pool().begin().await?;
    let s = sources::get_source(&mut tx, source)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no source"))?;
    let out = email::ingest_message(&mut tx, &env.rt.blobs, None, &s, raw, None).await?;
    tx.commit().await?;
    out.quarantine_id.ok_or_else(|| anyhow::anyhow!("not held: {out:?}"))
}

#[tokio::test]
async fn a_locked_lab_report_from_an_allowed_sender_reaches_the_review_queue_in_under_two_minutes() -> R {
    ownhealth_ingest_pdf::register();
    ownhealth_inbox::register();
    sources::register();
    let env = env().await?;
    let imap = FakeImap::start(IMAP_USER, IMAP_PASS, Mode::Plain).await?;
    let source = mailbox(&env, imap.addr.port()).await?;
    let mut c = env.pool().acquire().await?;
    let rule = email::list_rules(&mut c, source).await?[0].id;
    email::add_pdf_password(
        &mut c,
        &sb(&env)?,
        rule,
        &SecretString::new("12345678Z"),
        Some("DNI de Alex"),
    )
    .await?;

    // PDFium scans the system fonts the first time a process opens a PDF that uses a standard font
    // (about 20 s on a Mac, next to nothing in the container). A server pays it once, at its first
    // PDF, so it stays out of the timed window: open one PDF first.
    let warm = fixture("labslips/injection/inj-paperless-note.pdf")?;
    tokio::task::spawn_blocking(move || ownhealth_ingest_pdf::extract::extract(&warm).map(|_| ())).await??;

    // The worst case: the source was polled a moment before the mail arrived.
    sqlx::query("update source set last_run_at = now() where id = $1")
        .bind(source)
        .execute(&mut *c)
        .await?;
    let locked = fixture("A-email/labnorte-locked-12345678Z.pdf")?;
    let mail = Mail::new("ln-al7@labnorte.example", LAB)
        .auth(format!(
            "{TRUSTED}; dkim=pass header.d=labnorte.example; spf=pass smtp.mailfrom={LAB}"
        ))
        .attach("LN-20261102-AL7.pdf", "application/pdf", locked)
        .build();
    imap.deliver(mail);
    imap.deliver(fixture("labslips/injection/inj-email-body.eml")?);
    imap.deliver(fixture("A-email/injection/inj-email-body-unknown-sender.eml")?);

    // Test clock: the scheduler (every SCHEDULER_SECONDS) picks the source up exactly one poll
    // interval after its last run, never before.
    let back = |secs: i32| {
        sqlx::query("update source set last_run_at = now() - make_interval(secs => $2) where id = $1")
            .bind(source)
            .bind(secs)
    };
    back(email::DEFAULT_POLL_SECONDS - 1).execute(&mut *c).await?;
    assert!(sources::schedule_due(&mut c).await?.is_empty());
    back(email::DEFAULT_POLL_SECONDS).execute(&mut *c).await?;
    let started = Instant::now();
    assert_eq!(sources::schedule_due(&mut c).await?.len(), 1);
    drain(&job_ctx(&env)).await?;
    let work = started.elapsed();
    let worst = Duration::from_secs(email::DEFAULT_POLL_SECONDS as u64 + SCHEDULER_SECONDS) + work;
    eprintln!("email exit criterion: worst case {worst:?} (work {work:?})");
    assert!(worst < Duration::from_secs(120), "worst case {worst:?} (work {work:?})");

    // the run: three messages, two imported, one held; the mailbox emptied into Done
    let (status, new, quarantined): (String, i32, i32) = sqlx::query_as(
        "select status, items_new, items_quarantined from source_run where source_id = $1 and finished_at is not null",
    )
    .bind(source)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!((status.as_str(), new, quarantined), ("ok", 2, 1));
    assert_eq!((imap.count("INBOX"), imap.count(email::DEFAULT_DONE_FOLDER)), (0, 3));

    // the unlocked copy was read: its four rows are accepted or waiting in the review queue
    let copy: Uuid = sqlx::query_scalar("select id from document where derived_from is not null and profile_id = $1")
        .bind(env.profile("alex"))
        .fetch_one(&mut *c)
        .await?;
    let states: Vec<String> = sqlx::query_scalar(
        "select cr.state from candidate_row cr join extraction_run er on er.id = cr.extraction_run_id \
         where er.document_id = $1 order by cr.page_no",
    )
    .bind(copy)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(states.len(), 4, "{states:?}");
    assert!(
        states.iter().all(|s| s == "auto_accepted" || s == "in_review"),
        "{states:?}"
    );
    // the shared injection fixture: the clean attachment imports, the body never becomes a value
    let planted: i64 = sqlx::query_scalar(
        "select count(*) from candidate_row where cells::text like '%\"45\"%' or cells::text like '%CANARY%'",
    )
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(planted, 0);
    let held: i64 = sqlx::query_scalar("select count(*) from quarantine_item where status = 'held'")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(held, 1);
    Ok(())
}

#[tokio::test]
async fn quarantine_routes_list_release_and_delete() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let pdf = fixture("labslips/injection/inj-metadata.pdf")?;
    let raw = Mail::new("rel@clinica-norte.example", "citas@clinica-norte.example")
        .attach("informe.pdf", "application/pdf", pdf)
        .build();
    let q1 = hold(&env, source, &raw).await?;
    let q2 = hold(&env, source, &fixture("A-email/injection/inj-email-subject.eml")?).await?;
    // each held message is sealed under its own item key, and goes once it is settled
    let held = |q: Uuid| -> anyhow::Result<usize> {
        let prefix = format!("pending/{}/", q.simple());
        let files = ownhealth_core::blobs::tree_files(&env.rt.settings.blobs_path())?;
        Ok(files.keys().filter(|k| k.starts_with(&prefix)).count())
    };
    assert_eq!((held(q1)?, held(q2)?), (1, 1));

    let r = env.anon().get("/api/inboxes/quarantine").await?;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex.get("/api/inboxes/quarantine").await?;
    assert_eq!(r.status, StatusCode::OK);
    let items = r.json.as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 2);
    let injected = items
        .iter()
        .find(|i| i["id"] == json!(q2))
        .ok_or_else(|| anyhow::anyhow!("q2 missing"))?;
    // free text from a stranger goes out only inside the untrusted envelope
    assert_eq!(injected["subject"]["trust"], "untrusted_text");
    assert_eq!(injected["subject"]["origin"], "email_subject");
    let flat = serde_json::to_string(&items)?;
    for item in &items {
        let mut v = item.clone();
        v["subject"] = Value::Null;
        if let Some(a) = v["attachments"].as_array_mut() {
            for f in a {
                assert!(f["filename"].is_null() || f["filename"]["trust"] == "untrusted_text");
                f["filename"] = Value::Null;
            }
        }
        assert!(!serde_json::to_string(&v)?.contains("CANARY"), "{v}");
    }
    assert!(flat.contains("CANARY-EMAIL-SUBJECT-3"));

    // releasing needs step-up and the right to manage the profile
    let path = format!("/api/inboxes/quarantine/{q1}/release");
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale.post(&path, &json!({"profile_id": env.profile("lucia")})).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    let r = alex.post(&path, &json!({"profile_id": env.profile("carmen")})).await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.json);
    let r = alex
        .post(
            &path,
            &json!({"profile_id": env.profile("lucia"), "allow_sender": true}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.json["document_ids"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        (held(q1)?, held(q2)?),
        (0, 1),
        "the released message stayed under its item key"
    );
    let r = alex.post(&path, &json!({"profile_id": env.profile("lucia")})).await?;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let senders = alex.get(&format!("/api/inboxes/{source}/senders")).await?;
    assert!(senders.json.as_array().is_some_and(|a| {
        a.iter()
            .any(|s| s["pattern"] == "citas@clinica-norte.example" && s["profile_id"] == json!(env.profile("lucia")))
    }));
    let audits = env
        .scalar_i64("select count(*) from audit_event where action = 'quarantine.release_and_allow'")
        .await?;
    assert_eq!(audits, 1);

    // delete, and the lists by status
    let r = alex.delete(&format!("/api/inboxes/quarantine/{q2}")).await?;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(held(q2)?, 0, "the deleted message stayed under its item key");
    assert_eq!(alex.get("/api/inboxes/quarantine").await?.json, json!([]));
    let all = alex.get("/api/inboxes/quarantine?status=all").await?.json;
    assert_eq!(all.as_array().map(Vec::len), Some(2));
    let r = alex.delete(&format!("/api/inboxes/quarantine/{q2}")).await?;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = alex.get("/api/inboxes/quarantine?status=bogus").await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

impl support::Client {
    /// What the list of mail says of the sizes of the attachments of `q`.
    async fn sizes(&mut self, q: Uuid) -> anyhow::Result<Vec<Value>> {
        let all = self.get("/api/inboxes/quarantine?status=all").await?.json;
        let item = all.as_array().into_iter().flatten().find(|i| i["id"] == json!(q));
        let item = item.ok_or_else(|| anyhow::anyhow!("not listed: {all}"))?;
        let attachments = item["attachments"].as_array().into_iter().flatten();
        Ok(attachments.map(|a| a["size"].clone()).collect())
    }

    /// The files that the release of `q` into `profile` created.
    async fn release(&mut self, q: Uuid, profile: Uuid) -> anyhow::Result<Vec<Value>> {
        let path = format!("/api/inboxes/quarantine/{q}/release");
        let r = self.post(&path, &json!({"profile_id": profile})).await?;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
        Ok(r.json["document_ids"].as_array().cloned().unwrap_or_default())
    }

    async fn opens(&mut self, file: &Value) -> anyhow::Result<bool> {
        let path = format!("/api/documents/{}/file", file.as_str().unwrap_or_default());
        Ok(self.get(&path).await?.status == StatusCode::OK)
    }
}

/// A held mail with these attachments.
async fn hold_files(env: &Env, source: Uuid, id: &str, files: &[&Vec<u8>]) -> anyhow::Result<Uuid> {
    let id = format!("{id}@clinica-norte.example");
    let mut mail = Mail::new(&id, "citas@clinica-norte.example");
    for file in files {
        mail = mail.attach("informe.pdf", "application/pdf", file.to_vec());
    }
    hold(env, source, &mail.build()).await
}

/// Issue 599: a mail that waits shows the sizes of its attachments to everyone who manages the inbox. Once it is
/// released it shows none: an attachment can be a file that the reader may not open, or one that was already stored.
#[tokio::test]
async fn a_released_mail_shows_no_size() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let pdf = fixture("labslips/injection/inj-metadata.pdf")?;
    let size = json!(pdf.len());
    let first = hold_files(&env, source, "first", &[&pdf]).await?;
    let again = hold_files(&env, source, "again", &[&pdf]).await?;
    let waiting = hold_files(&env, source, "waiting", &[&pdf]).await?;
    // both manage the inbox; Alex may not open the files of Sam
    let mut sam = env.as_user(env.user("sam")).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(
        alex.sizes(first).await?,
        std::slice::from_ref(&size),
        "before the release"
    );
    let created = sam.release(first, env.profile("sam")).await?;
    assert_eq!(created.len(), 1);
    let known = sam.release(again, env.profile("sam")).await?;
    assert!(known.is_empty(), "the file was already stored: {known:?}");

    for (reader, opens) in [(&mut sam, true), (&mut alex, false)] {
        assert_eq!(reader.opens(&created[0]).await?, opens, "the file route");
        assert_eq!(reader.sizes(first).await?, [Value::Null], "created, opens {opens}");
        assert_eq!(
            reader.sizes(again).await?,
            [Value::Null],
            "already stored, opens {opens}"
        );
        let sizes = reader.sizes(waiting).await?;
        assert_eq!(sizes, std::slice::from_ref(&size), "waits, opens {opens}");
    }
    // who may open the file still finds its size in the details
    let path = format!("/api/documents/{}", created[0].as_str().unwrap_or_default());
    assert_eq!(sam.get(&path).await?.json["size_bytes"], size);
    Ok(())
}

#[tokio::test]
async fn sender_and_password_routes_never_return_a_password() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let senders = format!("/api/inboxes/{source}/senders");
    let r = alex
        .post(
            &senders,
            &json!({"pattern": "Citas@Clinica-Norte.example", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    let rule = r.json["id"].as_str().unwrap_or_default().to_string();
    let r = alex
        .post(
            &senders,
            &json!({"pattern": "citas@clinica-norte.example", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = alex
        .post(
            &senders,
            &json!({"pattern": "no-domain", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut stale = env.stale(env.user("alex")).await?;
    let r = stale
        .post(
            &senders,
            &json!({"pattern": "x.example", "profile_id": env.profile("alex")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let r = alex
        .post(
            &format!("/api/senders/{rule}/pdf-passwords"),
            &json!({"password": "12345678Z", "label": "DNI de Alex"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    let pw = r.json["id"].as_str().unwrap_or_default().to_string();
    let listed = alex.get(&senders).await?;
    let text = serde_json::to_string(&listed.json)?;
    assert!(text.contains("DNI de Alex") && !text.contains("12345678Z"), "{text}");

    // another household sees none of it
    let mut other = {
        let mut c = env.pool().acquire().await?;
        let fam = ownhealth_core::demo::create_rivera_family(&mut c, "Ortega").await?;
        drop(c);
        env.as_user(fam.user("alex")).await?
    };
    assert_eq!(other.get(&senders).await?.status, StatusCode::NOT_FOUND);
    assert_eq!(
        other.delete(&format!("/api/pdf-passwords/{pw}")).await?.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        other.delete(&format!("/api/senders/{rule}")).await?.status,
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        alex.delete(&format!("/api/pdf-passwords/{pw}")).await?.status,
        StatusCode::OK
    );
    assert_eq!(
        alex.delete(&format!("/api/senders/{rule}")).await?.status,
        StatusCode::OK
    );
    assert_eq!(
        env.scalar_i64("select count(*) from secret where purpose = 'pdf_password'")
            .await?,
        0
    );
    assert_eq!(
        alex.get("/api/inboxes/not-a-uuid/senders").await?.status,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

/// A password added for a sender opens the sender's locked PDF waiting in review. The audit log keeps
/// both: the password rule added, and the unlocked copy imported, like an upload or a share.
#[tokio::test]
async fn adding_a_password_that_opens_a_waiting_pdf_is_audited_with_its_import() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let raw = Mail::new("ln-al8@labnorte.example", LAB)
        .auth(format!(
            "{TRUSTED}; dkim=pass header.d=labnorte.example; spf=pass smtp.mailfrom={LAB}"
        ))
        .attach(
            "LN-20261102-AL8.pdf",
            "application/pdf",
            fixture("A-email/labnorte-locked-12345678Z.pdf")?,
        )
        .build();
    let mut tx = env.pool().begin().await?;
    let s = sources::get_source(&mut tx, source)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no source"))?;
    let out = email::ingest_message(&mut tx, &env.rt.blobs, Some(&sb(&env)?), &s, &raw, None).await?;
    tx.commit().await?;
    assert_eq!(
        out.document_ids.len(),
        1,
        "no password yet, so only the locked original: {out:?}"
    );
    let rule = {
        let mut c = env.pool().acquire().await?;
        email::list_rules(&mut c, source).await?[0].id
    };

    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            &format!("/api/senders/{rule}/pdf-passwords"),
            &json!({"password": "12345678Z", "label": "DNI de Alex"}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json);
    let pw = r.json["id"].as_str().unwrap_or_default().to_string();
    let unlocked: Vec<String> = serde_json::from_value(r.json["unlocked_document_ids"].clone())?;
    assert_eq!(unlocked.len(), 1, "{:?}", r.json);

    let rows = |action: &'static str| {
        sqlx::query_as::<_, (Option<String>, Option<Vec<String>>, Option<Uuid>)>(
            "select resource_type, resource_ids, profile_id from audit_event where action = $1",
        )
        .bind(action)
        .fetch_all(env.pool())
    };
    assert_eq!(
        rows("pdf_password.add").await?,
        vec![(
            Some("pdf_password_rule".into()),
            Some(vec![pw]),
            Some(env.profile("alex"))
        )]
    );
    assert_eq!(
        rows("import").await?,
        vec![(Some("document".into()), Some(unlocked), Some(env.profile("alex")))]
    );
    Ok(())
}

/// Held mail belongs to one household: another household's manager neither lists it nor deletes or
/// releases it.
#[tokio::test]
async fn another_household_cannot_list_delete_or_release_held_mail() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let raw = Mail::new("iso@clinica-norte.example", "citas@clinica-norte.example")
        .attach(
            "informe.pdf",
            "application/pdf",
            fixture("labslips/injection/inj-metadata.pdf")?,
        )
        .build();
    let q = hold(&env, source, &raw).await?;
    let (mut other, other_alex) = {
        let mut c = env.pool().acquire().await?;
        let fam = ownhealth_core::demo::create_rivera_family(&mut c, "Ortega").await?;
        drop(c);
        (env.as_user(fam.user("alex")).await?, fam.profile("alex"))
    };
    let r = other.get("/api/inboxes/quarantine?status=all").await?;
    assert_eq!((r.status, r.json.clone()), (StatusCode::OK, json!([])));
    let r = other.delete(&format!("/api/inboxes/quarantine/{q}")).await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = other
        .post(
            &format!("/api/inboxes/quarantine/{q}/release"),
            &json!({"profile_id": other_alex}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    let mut alex = env.as_user(env.user("alex")).await?;
    let mine = alex.get("/api/inboxes/quarantine").await?.json;
    assert!(
        mine.as_array()
            .is_some_and(|a| a.len() == 1 && a[0]["id"] == json!(q) && a[0]["status"] == "held"),
        "{mine}"
    );
    Ok(())
}

/// Removing a sender rule frees its sender to be routed into another profile, so it needs the same
/// rights as adding it: manage the rule's profile, and a fresh login. Sam only views Alex's profile.
#[tokio::test]
async fn removing_a_sender_needs_the_right_to_manage_its_profile() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let mut c = env.pool().acquire().await?;
    let rule = email::list_rules(&mut c, source).await?[0].id;
    let pw = email::add_pdf_password(&mut c, &sb(&env)?, rule, &SecretString::new("12345678Z"), None).await?;
    drop(c);
    let mut sam = env.as_user(env.user("sam")).await?;
    assert_eq!(
        sam.delete(&format!("/api/senders/{rule}")).await?.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sam.delete(&format!("/api/pdf-passwords/{pw}")).await?.status,
        StatusCode::FORBIDDEN
    );
    let mut stale = env.stale(env.user("alex")).await?;
    assert_eq!(
        stale.delete(&format!("/api/senders/{rule}")).await?.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(env.scalar_i64("select count(*) from sender_rule").await?, 1);
    assert_eq!(env.scalar_i64("select count(*) from pdf_password_rule").await?, 1);
    let mut alex = env.as_user(env.user("alex")).await?;
    assert_eq!(
        alex.delete(&format!("/api/senders/{rule}")).await?.status,
        StatusCode::OK
    );
    assert_eq!(
        env.scalar_i64("select count(*) from audit_event where action = 'sender_rule.delete'")
            .await?,
        1
    );
    Ok(())
}

/// The raw message of held mail `q` and the number of its sealed files.
async fn held_files(env: &Env, q: Uuid) -> anyhow::Result<(String, usize)> {
    let sha: String = sqlx::query_scalar("select encode(raw_blob, 'hex') from quarantine_item where id = $1")
        .bind(q)
        .fetch_one(env.pool())
        .await?;
    let prefix = format!("pending/{}/", q.simple());
    let files = ownhealth_core::blobs::tree_files(&env.rt.settings.blobs_path())?;
    Ok((sha, files.keys().filter(|k| k.starts_with(&prefix)).count()))
}

/// A backup whose database snapshot still shows a mail as held keeps the mail's file, even when the
/// mail is released while the backup runs: the release leaves the sealed copy until the backup has
/// copied the files, the sweep removes it after, and the restore opens the mail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_taken_while_a_held_mail_is_released_keeps_the_mail_and_restores_it() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let raw = Mail::new("bk@clinica-norte.example", "citas@clinica-norte.example")
        .attach(
            "informe.pdf",
            "application/pdf",
            fixture("labslips/injection/inj-metadata.pdf")?,
        )
        .build();
    let q = hold(&env, source, &raw).await?;
    let (sha, files) = held_files(&env, q).await?;
    assert_eq!(files, 1);
    // A table the release never touches, locked so the backup stops right after its snapshot: its
    // pg_dump and its row counts wait here, which holds the window open.
    let mut gate = env.pool().begin().await?;
    sqlx::query("lock table public.ocr_run in access exclusive mode")
        .execute(&mut *gate)
        .await?;
    let dest = env.dir.path().join("race-backup").join("staging");
    let settings = env.settings.clone();
    let backup = tokio::spawn(async move { ownhealth_ops::backup(&settings, &dest).await });
    let waiting = "select count(*) from pg_locks where relation = 'public.ocr_run'::regclass and not granted";
    let started = Instant::now();
    while env.scalar_i64(waiting).await? == 0 {
        anyhow::ensure!(
            started.elapsed() < Duration::from_secs(60),
            "the backup never reached its snapshot"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            &format!("/api/inboxes/quarantine/{q}/release"),
            &json!({"profile_id": env.profile("lucia")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(
        held_files(&env, q).await?.1,
        1,
        "the released mail's file went while a backup was copying the files"
    );
    gate.rollback().await?;
    let archive = backup.await??;
    // the copy is done: the next sweep removes the settled mail's folder
    let mut c = env.pool().acquire().await?;
    assert!(env.rt.blobs.sweep_unkeyed(&mut c).await? >= 1);
    drop(c);
    assert_eq!(
        held_files(&env, q).await?.1,
        0,
        "the sweep left the settled mail's folder"
    );
    let report = ownhealth_ops::verify_restore(&env.settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    assert_eq!(report["blobs"]["missing"], json!([]), "{report:#}");
    // the restore is the database at the snapshot: the mail is held there, and it opens
    let fresh_db = ownhealth_core::testing::TestDb::empty().await?;
    let mut fresh = fresh_db.settings(&env.dir.path().join("restored"))?;
    fresh.secrets_key = env.settings.secrets_key.clone();
    fresh.keyring_dir = Some(env.settings.keyring_path()); // the keys the backup left out
    let restored = ownhealth_ops::restore(&fresh, &archive).await?;
    assert_eq!(restored["ok"], true, "{restored:#}");
    let status: String = sqlx::query_scalar("select status from quarantine_item where id = $1")
        .bind(q)
        .fetch_one(&fresh_db.pool)
        .await?;
    assert_eq!(status, "held");
    let store = ownhealth_core::blobs::BlobStore::for_settings(&fresh)?;
    assert!(
        store.get_bytes(ownhealth_core::blobs::BlobOwner::Pending(q), &sha)? == raw,
        "the restored held mail does not open"
    );
    Ok(())
}

/// A release that finds the held message's file gone answers 404 `blob_missing` without naming the
/// file's hash.
#[tokio::test]
async fn a_release_whose_stored_message_is_gone_names_no_hash() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let raw = Mail::new("gone@clinica-norte.example", "citas@clinica-norte.example")
        .attach(
            "informe.pdf",
            "application/pdf",
            fixture("labslips/injection/inj-metadata.pdf")?,
        )
        .build();
    let q = hold(&env, source, &raw).await?;
    let (sha, _) = held_files(&env, q).await?;
    std::fs::remove_dir_all(
        env.rt
            .settings
            .blobs_path()
            .join("pending")
            .join(q.simple().to_string()),
    )?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            &format!("/api/inboxes/quarantine/{q}/release"),
            &json!({"profile_id": env.profile("lucia")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.json);
    // a code of its own, so a page says it in the person's language instead of the server's English
    assert_eq!(r.json["detail"]["code"], "blob_missing", "{:?}", r.json);
    let body = r.json.to_string();
    assert!(!body.contains(&sha), "the answer names the file's hash: {body}");
    assert!(!body.contains(&sha[..12]), "the answer names the file's hash: {body}");
    Ok(())
}

/// The removal jobs that wait, run to the end: how many ran.
async fn removals(env: &Env) -> anyhow::Result<usize> {
    ownhealth_auth::household::register();
    let kinds = [ownhealth_core::blobs::REMOVE_UPLOAD_JOB.to_string()];
    Ok(ownhealth_core::jobs::drain(&job_ctx(env), "core", 10, Some(&kinds)).await?)
}

/// Whether the profile `slug` has a stored copy of `bytes`.
fn stored(env: &Env, slug: &str, bytes: &[u8]) -> bool {
    let owner = ownhealth_core::blobs::BlobOwner::Profile(env.profile(slug));
    env.rt.blobs.exists(owner, &ownhealth_core::blobs::sha256_of(bytes))
}

/// A mail from the allowed lab, with its domain proven.
fn lab_mail(id: &str) -> Mail<'_> {
    Mail::new(id, LAB).auth(format!(
        "{TRUSTED}; dkim=pass header.d=labnorte.example; spf=pass smtp.mailfrom={LAB}"
    ))
}

async fn ingest(env: &Env, source: Uuid, raw: &[u8]) -> anyhow::Result<email::MessageOutcome> {
    let mut tx = env.pool().begin().await?;
    let s = sources::get_source(&mut tx, source)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no source"))?;
    let out = email::ingest_message(&mut tx, &env.rt.blobs, None, &s, raw, None).await?;
    tx.commit().await?;
    Ok(out)
}

/// An attachment that no import reads names no row: its copy goes, also when the mail holds it twice.
/// The mail itself is kept whole, and it answers as before.
#[tokio::test]
async fn an_attachment_no_import_reads_leaves_no_file() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let unread = b"synthetic device log 1".to_vec();
    let note = b"synthetic note".to_vec();
    let raw = lab_mail("unread-1@labnorte.example")
        .attach("equipo.bin", "application/octet-stream", unread.clone())
        .attach(
            "informe.pdf",
            "application/pdf",
            fixture("labslips/injection/inj-metadata.pdf")?,
        )
        .attach("copia.bin", "application/octet-stream", unread.clone())
        .attach("nota.txt", "text/plain", note.clone())
        .build();
    let out = ingest(&env, source, &raw).await?;
    assert_eq!(out.document_ids.len(), 1, "{out:?}");
    assert_eq!(
        out.skipped,
        [
            "attachment 1: unsupported_type",
            "attachment 3: unsupported_type",
            "attachment 4: unsupported_type"
        ]
    );
    let ran = removals(&env).await?;
    assert!(
        !stored(&env, "alex", &unread),
        "the attachment no import reads stayed on the disk"
    );
    assert_eq!(ran, 1, "one removal for the two copies of one attachment");
    assert!(!stored(&env, "alex", &note), "a text attachment was stored");
    assert!(stored(&env, "alex", &raw), "the mail itself went");
    // the mail was committed: sent again, it is known
    assert!(ingest(&env, source, &raw).await?.already_seen);
    Ok(())
}

/// The same for a held mail that a person releases: the copy under the profile goes, the mail stays.
#[tokio::test]
async fn a_released_mail_leaves_no_file_for_an_attachment_no_import_reads() -> R {
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let unread = b"synthetic device log 2".to_vec();
    let raw = Mail::new("unread-2@clinica-norte.example", "citas@clinica-norte.example")
        .attach("equipo.bin", "application/octet-stream", unread.clone())
        .build();
    let held = hold(&env, source, &raw).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let r = alex
        .post(
            &format!("/api/inboxes/quarantine/{held}/release"),
            &json!({"profile_id": env.profile("lucia")}),
        )
        .await?;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json);
    assert_eq!(r.json["document_ids"], json!([]));
    assert_eq!(
        r.json["problems"][0],
        json!({"code": "attachment_skipped", "message": "attachment 1: unsupported_type"})
    );
    let ran = removals(&env).await?;
    assert!(
        !stored(&env, "lucia", &unread),
        "the released attachment no import reads stayed on the disk"
    );
    assert_eq!(ran, 1);
    assert!(stored(&env, "lucia", &raw), "the released mail itself went");
    Ok(())
}

/// The removal reads who holds the bytes: a document or a waiting import of the profile keeps its file
/// when a mail brings the same bytes as an attachment that no import reads.
#[tokio::test]
async fn an_attachment_no_import_reads_keeps_the_file_of_a_document_and_of_a_waiting_import() -> R {
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::jobs::{EnqueueOptions, enqueue};
    let env = env().await?;
    let source = mailbox(&env, 1).await?;
    let (alex, household) = (env.profile("alex"), env.fam().household_id);
    let owner = ownhealth_core::blobs::BlobOwner::Profile(alex);
    let filed = b"synthetic file of a document".to_vec();
    let waiting = b"synthetic file of a waiting import".to_vec();
    let mut tx = env.pool().begin().await?;
    let (sha, size) = ownhealth_core::arrive::store_bytes(&mut tx, &env.rt.blobs, owner, filed.clone()).await?;
    create_document(
        &mut tx,
        &NewDocument::upload(
            household,
            Some(alex),
            &sha,
            "application/octet-stream",
            i64::try_from(size)?,
        ),
    )
    .await?;
    tx.commit().await?;
    let mut tx = env.pool().begin().await?;
    let (sha, _) = ownhealth_core::arrive::store_bytes(&mut tx, &env.rt.blobs, owner, waiting.clone()).await?;
    enqueue(
        &mut tx,
        "import.fit",
        &json!({"profile_id": alex, "household_id": household, "blob_sha256": sha}),
        EnqueueOptions::default(),
    )
    .await?;
    tx.commit().await?;

    let raw = lab_mail("unread-3@labnorte.example")
        .attach("uno.bin", "application/octet-stream", filed.clone())
        .attach("dos.bin", "application/octet-stream", waiting.clone())
        .build();
    let out = ingest(&env, source, &raw).await?;
    assert_eq!(out.skipped.len(), 2, "{out:?}");
    let ran = removals(&env).await?;
    assert!(stored(&env, "alex", &filed), "the file of a document went");
    assert!(stored(&env, "alex", &waiting), "the file of a waiting import went");
    assert_eq!(ran, 2, "a removal looked at each of the two files");
    Ok(())
}
