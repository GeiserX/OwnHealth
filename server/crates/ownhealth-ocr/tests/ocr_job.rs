//! `ocr.document` end to end with a stand-in reader: the page words come from the slip's own text
//! layer (what a perfect OCR would read), so these tests pin the routing, not the engine. The engine
//! itself is measured by `exit_criteria.rs` (feature `engine`) and the benchmark.
mod eval;
#[path = "../../ownhealth-ingest-pdf/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
use ownhealth_ingest_pdf::textlayer::read_pdf;
use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
use ownhealth_ocr::{ENGINE, OcrError, OcrPage, OcrWord, Reader, use_reader};
use serde_json::Value;
use sqlx::PgConnection;
use support::env::{Env, env, fake_normalizer};
use support::generate;
use uuid::Uuid;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A reader that "reads" the words of `pdf`'s text layer, page by page, at confidence `conf`.
fn text_reader(pdf: &[u8], conf: f32, calls: Arc<AtomicUsize>) -> Reader {
    let model = read_pdf(pdf).expect("a PDF");
    let pages: Vec<OcrPage> = model
        .pages
        .iter()
        .map(|p| OcrPage {
            page_no: p.page_no,
            width_pt: p.width,
            height_pt: p.height,
            words: p
                .visible()
                .iter()
                .map(|w| OcrWord {
                    text: w.text.clone(),
                    bbox: w.bbox(),
                    conf,
                })
                .collect(),
            engine: ENGINE.into(),
            engine_version: "test".into(),
            seconds: 0.0,
        })
        .collect();
    Arc::new(move |_rgb, _w, _h, _dpi, page_no| {
        calls.fetch_add(1, Ordering::SeqCst);
        pages
            .iter()
            .find(|p| p.page_no == page_no)
            .cloned()
            .ok_or_else(|| OcrError::Engine(format!("no page {page_no}")))
    })
}

fn reader_on(pdf: &[u8], conf: f32) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    use_reader(Some((text_reader(pdf, conf, calls.clone()), "test-models".into())));
    calls
}

async fn setup() -> anyhow::Result<Env> {
    let e = env().await?;
    ownhealth_ocr::register();
    fake_normalizer();
    Ok(e)
}

/// Store `data` for `person`, run `import.pdf` with the `ocr` profile on, then every queued OCR job.
async fn import_with_ocr(e: &Env, c: &mut PgConnection, data: &[u8], mime: &str, person: &str) -> anyhow::Result<Uuid> {
    let ext = if mime == "application/pdf" { "pdf" } else { "jpg" };
    let doc = e.store(c, data, person, mime, &format!("scan.{ext}")).await?;
    let summary = import_pdf_opts(
        &mut *c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("ocr_queued"), Some(&1), "{summary:?}");
    assert_eq!(state(c, doc).await?, "queued");
    assert_eq!(
        open_pending(c, doc).await?,
        0,
        "a queued scan files no pending_document"
    );
    run_ocr_queue(e).await?;
    Ok(doc)
}

async fn run_ocr_queue(e: &Env) -> anyhow::Result<()> {
    let ctx = e.job_context();
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    while let Some(job) = ownhealth_core::jobs::run_one(&ctx, "ocr", Some(&kinds)).await? {
        let (status, error): (String, Option<String>) =
            sqlx::query_as("select state, last_error from job where id = $1")
                .bind(job.id)
                .fetch_one(&e.db.pool)
                .await?;
        assert_eq!(status, "done", "ocr.document job {} ended {status}: {error:?}", job.id);
    }
    Ok(())
}

async fn state(c: &mut PgConnection, doc: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select ocr_state from document where id = $1")
        .bind(doc)
        .fetch_one(c)
        .await?)
}

async fn open_pending(c: &mut PgConnection, doc: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and kind = 'pending_document' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(c)
    .await?)
}

fn scan(pdf: &[u8]) -> Vec<u8> {
    // the stand-in reader ignores the pixels: a coarse raster keeps the test fast
    generate::scanned(pdf, 36.0)
}

#[tokio::test]
async fn every_row_of_a_scan_gets_exactly_one_outcome() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, truth) = generate::render(&ln, None);
    let calls = reader_on(&pdf, 0.995);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let o = eval::outcomes(&mut c, "labnorte", doc, &truth).await?;
    assert!(o.truth >= 30, "{o:?}");
    assert!(
        o.dropped.is_empty() && o.duplicated.is_empty() && o.pending.is_empty(),
        "{o:?}"
    );
    assert_eq!(o.accepted + o.review, o.truth, "{o:?}");
    assert_eq!(o.tp, o.truth, "a perfect reading finds every row: {o:?}");
    assert!(o.false_auto.is_empty(), "{o:?}");
    // a matched template and a sure recognizer: OCR rows can auto-accept (at 0.98, not 0.95)
    assert!(o.accepted > 0, "{o:?}");

    assert_eq!(state(&mut c, doc).await?, "done");
    assert_eq!(open_pending(&mut c, doc).await?, 0);
    let pages: Vec<(i32, String, bool)> = sqlx::query_as(
        "select page_no, word_layer, text_layer_ok from document_page where document_id = $1 order by page_no",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(pages, [1, 2, 3].map(|n| (n, "ocr".to_string(), false)));
    let runs: Vec<(String, i32, String)> =
        sqlx::query_as("select status, word_count, models_sha256 from ocr_run where document_id = $1 order by page_no")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(runs.len(), 3);
    assert!(
        runs.iter()
            .all(|(s, n, m)| s == "done" && *n > 20 && m == "test-models"),
        "{runs:?}"
    );
    let layers: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "select c.word_layer, c.grounding from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
         where r.document_id = $1",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(layers.len(), o.truth);
    assert!(
        layers
            .iter()
            .all(|(l, g)| l.as_deref() == Some("ocr") && g.as_deref() == Some("grounded")),
        "{layers:?}"
    );
    let engine: String = sqlx::query_scalar("select engine from extraction_run where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(engine, ENGINE);

    // the job again (a retry, a second enqueue): nothing is read or routed twice
    let again = ownhealth_ocr::ocr_document(&e.job_context(), doc, &[1, 2, 3]).await?;
    assert_eq!(again["pages_read"], 0, "{again}");
    assert_eq!(calls.load(Ordering::SeqCst), 3, "no page is read twice");
    assert_eq!(state(&mut c, doc).await?, "done");
    let o2 = eval::outcomes(&mut c, "labnorte", doc, &truth).await?;
    assert_eq!((o2.extracted, o2.duplicated.len()), (o.extracted, 0));
    use_reader(None);
    Ok(())
}

/// The run of a scan names the `ocr.document` job that read it, never the `import.pdf` job that sent it to OCR. A
/// reading without a job names none.
#[tokio::test]
async fn the_run_of_a_scan_names_the_job_that_read_it() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    for by_a_job in [true, false] {
        let e = setup().await?;
        let mut c = e.conn().await?;
        reader_on(&pdf, 0.99);
        let doc = if by_a_job {
            import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?
        } else {
            let doc = e
                .store(&mut c, &scan(&pdf), "alex", "application/pdf", "scan.pdf")
                .await?;
            let options = ImportOptions {
                threshold: DEFAULT_THRESHOLD,
                ocr: true,
            };
            import_pdf_opts(&mut c, &e.blobs, doc, false, options).await?;
            ownhealth_ocr::ocr_document(&e.job_context(), doc, &[1, 2, 3]).await?;
            doc
        };
        use_reader(None);
        let named: Vec<Option<i64>> = sqlx::query_scalar("select job_id from extraction_run where document_id = $1")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
        let job: i64 =
            sqlx::query_scalar("select id from job where kind = 'ocr.document' and payload->>'document_id' = $1::text")
                .bind(doc)
                .fetch_one(&mut *c)
                .await?;
        assert_eq!(named, [by_a_job.then_some(job)], "read by a job: {by_a_job}");
    }
    Ok(())
}

/// While one worker reads a scan, its lease ends and another worker gets the job, reads the scan and finishes. The first
/// one then stores nothing, whether it could read the pages or not: no second run, no page that waits, and the scan
/// stays read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_lost_the_job_leaves_the_scan_as_it_was_read() -> anyhow::Result<()> {
    use ownhealth_core::jobs::{JobContext, reap_expired, run_one};
    let _turn = TURN.lock().await;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    for readable in [true, false] {
        let e = setup().await?;
        let mut c = e.conn().await?;
        let doc = e
            .store(&mut c, &scan(&pdf), "alex", "application/pdf", "scan.pdf")
            .await?;
        let options = ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        };
        import_pdf_opts(&mut c, &e.blobs, doc, false, options).await?;

        let read = text_reader(&pdf, 0.99, Arc::new(AtomicUsize::new(0)));
        let (pool, next, next_kinds) = (e.db.pool.clone(), e.job_context(), kinds.clone());
        let handle = tokio::runtime::Handle::current();
        let (started, lost) = (AtomicBool::new(false), AtomicBool::new(false));
        let late: Reader = Arc::new(move |rgb, w, h, dpi, page_no| {
            if !started.swap(true, Ordering::SeqCst) {
                handle
                    .block_on(async {
                        sqlx::query(
                            "update job set locked_until = now() - interval '1 second' where state = 'running'",
                        )
                        .execute(&pool)
                        .await?;
                        let ended = reap_expired(&pool).await?;
                        anyhow::ensure!(ended == 1, "the lease did not end");
                        sqlx::query("update job set run_after = now() where state = 'queued'")
                            .execute(&pool)
                            .await?;
                        let ran = run_one(&next, "ocr", Some(&next_kinds)).await?;
                        anyhow::ensure!(ran.is_some(), "no other worker got the job");
                        anyhow::Ok(())
                    })
                    .expect("the other worker");
                lost.store(true, Ordering::SeqCst);
            }
            if lost.load(Ordering::SeqCst) && !readable {
                return Err(OcrError::Engine("unreadable".into()));
            }
            read(rgb, w, h, dpi, page_no)
        });
        use_reader(Some((late, "test-models".into())));
        let ctx = JobContext {
            worker_id: "late".into(),
            ..e.job_context()
        };
        let ran = run_one(&ctx, "ocr", Some(&kinds)).await;
        use_reader(None);
        let job = ran?.ok_or_else(|| anyhow::anyhow!("no OCR job ran"))?.id;

        let runs: Vec<Option<i64>> = sqlx::query_scalar("select job_id from extraction_run where document_id = $1")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
        assert_eq!(runs, [Some(job)], "readable: {readable}: one run");
        let stored = (state(&mut c, doc).await?, open_pending(&mut c, doc).await?);
        assert_eq!(stored, ("done".to_string(), 0), "readable: {readable}");
        let pages: Vec<(i32, String)> =
            sqlx::query_as("select page_no, status from ocr_run where document_id = $1 order by page_no, id")
                .bind(doc)
                .fetch_all(&mut *c)
                .await?;
        assert_eq!(
            pages,
            [1, 2, 3].map(|n| (n, "done".to_string())),
            "readable: {readable}"
        );
        let ended: (String, Option<String>) = sqlx::query_as("select state, last_error from job where id = $1")
            .bind(job)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(ended, ("done".to_string(), None), "readable: {readable}");
    }
    Ok(())
}

/// A worker stops just before it says that it reads the scan. Its lease ends and another worker does the whole job. When
/// the first one goes on, it leaves the state of the scan as it is and reads no page. The same holds when it found no
/// page to read, while the scan is read for another job.
#[tokio::test]
async fn a_worker_that_lost_the_job_before_it_reads_changes_nothing() -> anyhow::Result<()> {
    use ownhealth_core::arrive::{OCR_JOB, enqueue_ocr, set_ocr_state};
    use ownhealth_core::jobs::{JobContext, reap_expired, run_one};
    const GATE: i64 = 26;
    let _turn = TURN.lock().await;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let kinds = [OCR_JOB.to_string()];
    for scanned in [true, false] {
        let e = setup().await?;
        let mut c = e.conn().await?;
        let calls = reader_on(&pdf, 0.99);
        let data = if scanned { scan(&pdf) } else { pdf.clone() };
        let doc = e.store(&mut c, &data, "alex", "application/pdf", "scan.pdf").await?;
        let options = ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        };
        import_pdf_opts(&mut c, &e.blobs, doc, false, options).await?;
        if !scanned {
            enqueue_ocr(&mut c, doc, &[1, 2, 3], "test").await?;
        }

        // the first write of the late worker to a document waits here, before it locks the row
        sqlx::raw_sql(
            "create function late_worker_waits() returns trigger language plpgsql as $$ begin \
               if current_setting('application_name') = 'late' then perform pg_advisory_xact_lock_shared(26); end if; \
               return null; end $$; \
             create trigger late_worker_waits before update on document \
               for each statement execute function late_worker_waits();",
        )
        .execute(&e.db.pool)
        .await?;
        sqlx::query("select pg_advisory_lock($1)")
            .bind(GATE)
            .execute(&mut *c)
            .await?;
        let named = (*e.db.pool.connect_options()).clone().application_name("late");
        let ctx = JobContext {
            pool: sqlx::postgres::PgPoolOptions::new()
                .max_connections(5)
                .connect_with(named)
                .await?,
            worker_id: "late".into(),
            ..e.job_context()
        };
        let late_kinds = kinds.clone();
        let late = tokio::spawn(async move { run_one(&ctx, "ocr", Some(&late_kinds)).await });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and application_name = 'late' and wait_event_type = 'Lock' and wait_event = 'advisory')",
            )
            .fetch_one(&mut *c)
            .await?;
            if waits {
                break;
            }
            anyhow::ensure!(!late.is_finished(), "the late worker did not wait");
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "no late worker");
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        let expired = "update job set locked_until = now() - interval '1 second' where state = 'running'";
        sqlx::query(expired).execute(&mut *c).await?;
        assert_eq!(reap_expired(&e.db.pool).await?, 1, "the lease ends");
        sqlx::query("update job set run_after = now() where state = 'queued'")
            .execute(&mut *c)
            .await?;
        run_ocr_queue(&e).await?;
        let expected = if scanned {
            ("done".to_string(), 3)
        } else {
            set_ocr_state(&mut c, doc, "running").await?;
            ("running".to_string(), 0)
        };
        let stored = (state(&mut c, doc).await?, calls.load(Ordering::SeqCst));
        assert_eq!(stored, expected, "scanned: {scanned}: the other worker");

        sqlx::query("select pg_advisory_unlock($1)")
            .bind(GATE)
            .execute(&mut *c)
            .await?;
        let ran = late.await?;
        use_reader(None);
        let job = ran?.ok_or_else(|| anyhow::anyhow!("no OCR job ran"))?.id;
        let stored = (state(&mut c, doc).await?, calls.load(Ordering::SeqCst));
        assert_eq!(stored, expected, "scanned: {scanned}: the late worker");
        let ended: (String, Option<String>) = sqlx::query_as("select state, last_error from job where id = $1")
            .bind(job)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(ended, ("done".to_string(), None), "scanned: {scanned}");
    }
    Ok(())
}

#[tokio::test]
async fn reviewed_ocr_keeps_high_confidence_rows_in_review() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let (pdf, truth) = generate::render(&generate::labnorte_3p(), None);
    let doc = e
        .store(&mut c, &scan(&pdf), "alex", "application/pdf", "reviewed-scan.pdf")
        .await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut c, doc).await?;
    reader_on(&pdf, 0.995);
    let summary = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert_eq!(summary.reasons.get("ocr_queued"), Some(&1));
    run_ocr_queue(&e).await?;
    use_reader(None);
    let o = eval::outcomes(&mut c, "labnorte", doc, &truth).await?;
    assert!(o.truth >= 30, "{o:?}");
    assert_eq!((o.accepted, o.review), (0, o.truth), "{o:?}");
    Ok(())
}

#[tokio::test]
async fn an_unsure_recognizer_sends_every_row_to_review() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, truth) = generate::render(&ln, None);
    reader_on(&pdf, 0.62);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    let o = eval::outcomes(&mut c, "labnorte", doc, &truth).await?;
    assert_eq!((o.accepted, o.review), (0, o.truth), "{o:?}");
    let confs: Vec<f32> = sqlx::query_scalar(
        "select c.row_conf from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
         where r.document_id = $1",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert!(
        !confs.is_empty() && confs.iter().all(|c| *c <= 0.62 + 1e-6),
        "{confs:?}"
    );
    use_reader(None);
    Ok(())
}

#[tokio::test]
async fn a_photo_is_read_like_a_scan() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, truth) = generate::render(&lay, None);
    reader_on(&pdf, 0.99);
    let page = eval::render_pages(&pdf, 50.0).remove(0);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&page)?;
    let person = truth["person"].as_str().unwrap_or("alex");
    let doc = import_with_ocr(&e, &mut c, &jpeg, "image/jpeg", person).await?;
    let o = eval::outcomes(&mut c, "photo", doc, &truth).await?;
    assert!(o.truth > 5, "{o:?}");
    assert!(
        o.dropped.is_empty() && o.duplicated.is_empty() && o.pending.is_empty(),
        "{o:?}"
    );
    assert_eq!(o.tp, o.truth, "{o:?}");
    // the image's own classification came from the OCR words
    let doc_type: Option<String> = sqlx::query_scalar("select doc_type from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(doc_type.as_deref(), Some("lab_report"));
    use_reader(None);
    Ok(())
}

#[tokio::test]
async fn a_photo_gets_a_page_fingerprint_that_matches_the_pdf_it_shows() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, truth) = generate::render(&lay, None);
    let person = truth["person"].as_str().unwrap_or("alex");
    let original = e.store(&mut c, &pdf, person, "application/pdf", "informe.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;

    // the phone's photo of the same page: the image is hashed as its one page (dedup level 2)
    reader_on(&pdf, 0.99);
    let page = eval::render_pages(&pdf, 50.0).remove(0);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&page)?;
    let photo = import_with_ocr(&e, &mut c, &jpeg, "image/jpeg", person).await?;
    use_reader(None);
    let hash = |doc: Uuid| {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "select phash from document_page where document_id = $1 and page_no = 1",
        )
        .bind(doc)
    };
    let mine = hash(photo).fetch_one(&mut *c).await?;
    let theirs = hash(original).fetch_one(&mut *c).await?;
    let bits = |h: &Option<Vec<u8>>| {
        h.as_deref()
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map(u64::from_be_bytes)
    };
    let (Some(a), Some(b)) = (bits(&mine), bits(&theirs)) else {
        anyhow::bail!("no page fingerprint: photo {mine:?}, pdf {theirs:?}");
    };
    assert!((a ^ b).count_ones() <= 6, "pHash distance {}", (a ^ b).count_ones());
    // the same report with its sample id: linked as an edition, which wins over "probably the same"
    let (near, supersedes): (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("select near_duplicate_of, supersedes_document from document where id = $1")
            .bind(photo)
            .fetch_one(&mut *c)
            .await?;
    assert!(
        near == Some(original) || supersedes == Some(original),
        "{near:?} {supersedes:?}"
    );
    Ok(())
}

#[tokio::test]
async fn without_an_engine_the_scan_waits_for_an_agent() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    use_reader(None);
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    // the test settings point the models at a directory that does not exist
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    assert_eq!(state(&mut c, doc).await?, "failed");
    let items: Vec<Value> = sqlx::query_scalar(
        "select payload from review_item where document_id = $1 and kind = 'pending_document' and status = 'open'",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["why"], "ocr_failed");
    assert_eq!(items[0]["pages"], serde_json::json!([1, 2, 3]));
    let errors: Vec<Option<String>> =
        sqlx::query_scalar("select error from ocr_run where document_id = $1 and status = 'failed'")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(errors.len(), 3);
    assert!(
        errors.iter().all(|e| e
            .as_deref()
            .is_some_and(|e| e.contains("OCR engine") || e.contains("model"))),
        "{errors:?}"
    );
    let rows: i64 = sqlx::query_scalar(
        "select count(*) from candidate_row c join extraction_run r on r.id = c.extraction_run_id where r.document_id = $1",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(rows, 0);
    Ok(())
}

#[tokio::test]
async fn a_good_text_layer_is_never_read_again() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, _) = generate::render(&lay, None);
    let calls = reader_on(&pdf, 0.99);
    let doc = e.store_pdf(&mut c, &pdf, "slip.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, doc, false).await?;
    let before: i64 = sqlx::query_scalar("select count(*) from candidate_row")
        .fetch_one(&mut *c)
        .await?;
    // a stray job naming a page with a good text layer
    let out = ownhealth_ocr::ocr_document(&e.job_context(), doc, &[1]).await?;
    assert_eq!(out["pages_read"], 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let after: i64 = sqlx::query_scalar("select count(*) from candidate_row")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(before, after);
    let layer: String = sqlx::query_scalar("select word_layer from document_page where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(layer, "text_layer");
    use_reader(None);
    Ok(())
}

#[tokio::test]
async fn instructions_hidden_in_the_image_never_become_values() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let (_, pdf, _) = eval::ocr_injection_fixture();
    reader_on(&pdf, 0.99);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    eval::assert_injection_contained(&mut c, doc).await?;
    use_reader(None);
    Ok(())
}

#[tokio::test]
async fn the_demo_has_one_scanned_page_waiting_for_ocr() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, _) = generate::render(&lay, None);
    let report = e.store(&mut c, &pdf, "lucia", "application/pdf", "lucia.pdf").await?;
    for ocr in [false, true] {
        let mut settings = e.settings.clone();
        settings.ocr = ocr;
        let mut ctx = ownhealth_core::demo::DemoContext {
            settings,
            blobs: e.blobs.clone(),
            family: e.fam.clone(),
            as_of: chrono::NaiveDate::from_ymd_opt(2026, 9, 30).expect("a date"),
            documents: [("lucia:2026-09-14".to_string(), report)].into_iter().collect(),
            src_ids: Default::default(),
        };
        ownhealth_ocr::demo::seed_demo(&mut c, &mut ctx).await?;
        let (doc, state): (Uuid, String) = sqlx::query_as(
            "select id, ocr_state from document where mime = 'image/png' and profile_id = $1 order by created_at desc limit 1",
        )
        .bind(e.fam.profile("lucia"))
        .fetch_one(&mut *c)
        .await?;
        if ocr {
            assert_eq!(state, "queued");
            let queued: i64 = sqlx::query_scalar("select count(*) from job where queue = 'ocr' and state = 'queued'")
                .fetch_one(&mut *c)
                .await?;
            assert_eq!(queued, 1);
        } else {
            assert_eq!(state, "off");
            assert_eq!(open_pending(&mut c, doc).await?, 1);
        }
        sqlx::query("delete from review_item where document_id = $1")
            .bind(doc)
            .execute(&mut *c)
            .await?;
        sqlx::query("delete from document_source where document_id = $1")
            .bind(doc)
            .execute(&mut *c)
            .await?;
        sqlx::query("delete from document where id = $1")
            .bind(doc)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn turning_ocr_on_later_reads_the_scans_that_waited() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    let calls = reader_on(&pdf, 0.99);
    // two scans that arrived while OCR was off: one imported by 0.3.0 (`off`), one by 0.2.0, whose
    // documents the migration left at `not_needed`
    let mut docs = Vec::new();
    for (name, dpi) in [("scan-a.pdf", 36.0), ("scan-b.pdf", 40.0)] {
        let bytes = generate::scanned(&pdf, dpi);
        let doc = e.store(&mut c, &bytes, "alex", "application/pdf", name).await?;
        let off = ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: false,
        };
        import_pdf_opts(&mut c, &e.blobs, doc, false, off).await?;
        assert_eq!(
            (state(&mut c, doc).await?, open_pending(&mut c, doc).await?),
            ("off".into(), 1)
        );
        docs.push(doc);
    }
    sqlx::query("update document set ocr_state = 'not_needed' where id = $1")
        .bind(docs[1])
        .execute(&mut *c)
        .await?;
    // the worker starts with OCR on: every waiting scan is queued once, however often it starts
    assert_eq!(ownhealth_ocr::job::backfill(&e.db.pool).await?, 2);
    assert_eq!(ownhealth_ocr::job::backfill(&e.db.pool).await?, 0);
    let jobs: Vec<Value> = sqlx::query_scalar("select payload from job where queue = 'ocr' and kind = $1")
        .bind(ownhealth_core::arrive::OCR_JOB)
        .fetch_all(&mut *c)
        .await?;
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert!(
        jobs.iter().all(|j| j["pages"] == serde_json::json!([1, 2, 3])),
        "{jobs:?}"
    );
    for doc in &docs {
        assert_eq!(state(&mut c, *doc).await?, "queued");
        assert_eq!(
            open_pending(&mut c, *doc).await?,
            0,
            "the queued scan no longer waits for an agent"
        );
    }
    run_ocr_queue(&e).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    for doc in &docs {
        assert_eq!(state(&mut c, *doc).await?, "done");
    }
    use_reader(None);
    Ok(())
}

/// A reader that hands back `words` for page 1 (made-up lines of prose, no table) and fails every
/// page in `fail`; any other page is read from `pdf`'s text layer.
fn mixed_reader(pdf: &[u8], prose_on_1: bool, fail: &'static [i32]) {
    let calls = Arc::new(AtomicUsize::new(0));
    let text = text_reader(pdf, 0.99, calls);
    let prose = [
        "Informe de alta hospitalaria",
        "Servicio de Medicina Interna",
        "Evolución favorable durante el ingreso.",
        "Se recomienda reposo relativo y control en dos semanas.",
    ];
    let read: Reader = Arc::new(move |rgb, w, h, dpi, page_no| {
        if fail.contains(&page_no) {
            return Err(OcrError::Engine(format!("page {page_no} unreadable")));
        }
        if prose_on_1 && page_no == 1 {
            let mut words = Vec::new();
            for (i, line) in prose.iter().enumerate() {
                let top = 120.0 + 30.0 * i as f64;
                let mut x = 72.0;
                for t in line.split_whitespace() {
                    let x1 = x + 7.0 * t.chars().count() as f64;
                    words.push(OcrWord {
                        text: t.into(),
                        bbox: [x, top, x1, top + 12.0],
                        conf: 0.99,
                    });
                    x = x1 + 5.0;
                }
            }
            return Ok(OcrPage {
                page_no,
                width_pt: 595.0,
                height_pt: 842.0,
                words,
                engine: ENGINE.into(),
                engine_version: "test".into(),
                seconds: 0.0,
            });
        }
        text(rgb, w, h, dpi, page_no)
    });
    use_reader(Some((read, "test-models".into())));
}

async fn pending_items(c: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select payload from review_item where document_id = $1 and kind = 'pending_document' and status = 'open'",
    )
    .bind(doc)
    .fetch_all(c)
    .await?)
}

#[tokio::test]
async fn a_scan_that_is_not_a_lab_report_and_holds_no_table_waits_after_ocr() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, _) = generate::render(&lay, None);
    let one_page = scan(&pdf);
    mixed_reader(&pdf, true, &[]);
    let doc = import_with_ocr(&e, &mut c, &one_page, "application/pdf", "alex").await?;
    use_reader(None);
    let doc_type: Option<String> = sqlx::query_scalar("select doc_type from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_ne!(doc_type.as_deref(), Some("lab_report"));
    let items = pending_items(&mut c, doc).await?;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["why"], "no_table");
    assert_eq!(items[0]["pages"], serde_json::json!([1]));
    Ok(())
}

#[tokio::test]
async fn a_page_ocr_cannot_read_waits_as_ocr_failed_next_to_the_pages_it_read() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    mixed_reader(&pdf, false, &[3]);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    let items = pending_items(&mut c, doc).await?;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["why"], "ocr_failed", "{items:?}");
    assert_eq!(items[0]["pages"], serde_json::json!([3]), "{items:?}");
    use_reader(None);
    Ok(())
}

#[tokio::test]
async fn pages_without_a_table_and_pages_ocr_failed_on_share_one_item() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    mixed_reader(&pdf, true, &[2, 3]);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    use_reader(None);
    let items = pending_items(&mut c, doc).await?;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["pages"], serde_json::json!([1, 2, 3]), "{items:?}");
    assert_eq!(
        items[0]["page_why"],
        serde_json::json!({"1": "no_table", "2": "ocr_failed", "3": "ocr_failed"}),
        "{items:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_scan_moved_to_another_profile_is_read_again_for_it() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, truth) = generate::render(&ln, None);
    let calls = reader_on(&pdf, 0.995);
    let doc = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", "alex").await?;
    let o = eval::outcomes(&mut c, "labnorte", doc, &truth).await?;
    assert_eq!(o.accepted + o.review, o.truth, "{o:?}");

    let sam = e.fam.profile("sam");
    // the move re-seals the files under Sam's key
    ownhealth_ingest_pdf::assign_document_as_system(&mut c, &e.blobs, doc, sam, e.fam.user("alex"), None).await?;
    // the forced import.pdf the move queued, with the `ocr` profile on
    let s = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        true,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert_eq!(s.reasons.get("ocr_queued"), Some(&1), "{s:?}");
    run_ocr_queue(&e).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 6, "every page is read again");
    use_reader(None);

    let live: i64 = sqlx::query_scalar(
        "select count(*) from observation where document_id = $1 and profile_id = $2 and status in ('current', 'provisional')",
    )
    .bind(doc)
    .bind(sam)
    .fetch_one(&mut *c)
    .await?;
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and profile_id = $2 and kind = 'candidate_row' \
         and status = 'open'",
    )
    .bind(doc)
    .bind(sam)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        usize::try_from(live + waiting)?,
        o.truth,
        "every row is stored or waits for sam"
    );
    assert_eq!(state(&mut c, doc).await?, "done");
    Ok(())
}

#[tokio::test]
async fn a_photo_moved_to_another_profile_is_read_again_for_it() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, truth) = generate::render(&lay, None);
    let calls = reader_on(&pdf, 0.99);
    let page = eval::render_pages(&pdf, 50.0).remove(0);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&page)?;
    let person = truth["person"].as_str().unwrap_or("alex");
    let doc = import_with_ocr(&e, &mut c, &jpeg, "image/jpeg", person).await?;
    let o = eval::outcomes(&mut c, "photo", doc, &truth).await?;
    assert_eq!(o.accepted + o.review, o.truth, "{o:?}");

    let to = e.fam.profile(if person == "sam" { "alex" } else { "sam" });
    // the move re-seals the files under the new profile's key
    ownhealth_ingest_pdf::assign_document_as_system(&mut c, &e.blobs, doc, to, e.fam.user("alex"), None).await?;
    let s = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        true,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert_eq!(s.reasons.get("ocr_queued"), Some(&1), "{s:?}");
    run_ocr_queue(&e).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 2, "the photo is read again");
    use_reader(None);

    let live: i64 = sqlx::query_scalar(
        "select count(*) from observation where document_id = $1 and profile_id = $2 and status in ('current', 'provisional')",
    )
    .bind(doc)
    .bind(to)
    .fetch_one(&mut *c)
    .await?;
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and profile_id = $2 and kind = 'candidate_row' \
         and status = 'open'",
    )
    .bind(doc)
    .bind(to)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(
        usize::try_from(live + waiting)?,
        o.truth,
        "every row is stored or waits for the new profile"
    );
    assert_eq!(state(&mut c, doc).await?, "done");
    Ok(())
}

/// Dedup level 2 positive control: once OCR has read a scan's words, a scan of a report we hold
/// matches it on its page fingerprints, and a scan of another report from the same template does not.
/// (On import the edition link wins over the "probably the same" flag; this pins the match under it.)
#[tokio::test]
async fn a_scan_of_a_report_we_hold_matches_it_once_ocr_reads_it() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let lay = generate::layouts().remove(0);
    let (pdf, truth) = generate::render(&lay, None);
    let person = truth["person"].as_str().unwrap_or("alex");
    let original = e.store(&mut c, &pdf, person, "application/pdf", "informe.pdf").await?;
    ownhealth_ingest_pdf::import_pdf(&mut c, &e.blobs, original, false).await?;

    reader_on(&pdf, 0.99);
    let same = import_with_ocr(&e, &mut c, &scan(&pdf), "application/pdf", person).await?;
    let near = ownhealth_core::dedup::find_near_duplicate(&mut c, same).await?;
    assert_eq!(near.map(|n| n.document_id), Some(original));

    // next month's report from the same lab: the same layout, other values, date and sample
    let (next, _) = generate::render(
        &generate::Layout {
            seed: lay.seed + 7,
            collected: "2026-10-14",
            sample: "S-0002".into(),
            ..lay.clone()
        },
        None,
    );
    reader_on(&next, 0.99);
    let other = import_with_ocr(&e, &mut c, &scan(&next), "application/pdf", person).await?;
    use_reader(None);
    let near = ownhealth_core::dedup::find_near_duplicate(&mut c, other).await?;
    assert_eq!(near.map(|n| n.document_id), None, "another report is not the same");
    Ok(())
}

/// A scan that moves to another profile while OCR reads it: the word layers the job writes after
/// the move are stored for the profile the document has now, so they open for it. The worker runs
/// with its own keyring, as the worker process does, and it read the scan as the old profile's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_moved_while_ocr_reads_it_keeps_its_word_layers_for_the_new_profile() -> anyhow::Result<()> {
    use ownhealth_core::blobs::{BlobOwner, BlobStore};
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    let doc = e
        .store(&mut c, &scan(&pdf), "alex", "application/pdf", "scan.pdf")
        .await?;
    let s = import_pdf_opts(
        &mut c,
        &e.blobs,
        doc,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert_eq!(s.reasons.get("ocr_queued"), Some(&1), "{s:?}");
    let sam = e.fam.profile("sam");
    // the reader moves the scan to Sam the first time it is called, and commits the move
    let read = text_reader(&pdf, 0.995, Arc::new(AtomicUsize::new(0)));
    let (pool, app, user) = (e.db.pool.clone(), e.blobs.clone(), e.fam.user("alex"));
    let handle = tokio::runtime::Handle::current();
    let once = Arc::new(std::sync::Once::new());
    let moving: Reader = Arc::new(move |rgb, w, h, dpi, page_no| {
        once.call_once(|| {
            handle
                .block_on(async {
                    let mut tx = pool.begin().await?;
                    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &app, doc, sam, user, None).await?;
                    tx.commit().await?;
                    anyhow::Ok(())
                })
                .expect("the move");
        });
        read(rgb, w, h, dpi, page_no)
    });
    use_reader(Some((moving, "test-models".into())));
    let ctx = ownhealth_core::jobs::JobContext {
        blobs: BlobStore::for_settings(&e.settings)?,
        ..e.job_context()
    };
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    let ran = ownhealth_core::jobs::run_one(&ctx, "ocr", Some(&kinds)).await;
    use_reader(None);
    let job = ran?.ok_or_else(|| anyhow::anyhow!("no OCR job ran"))?;
    let (state, error): (String, Option<String>) = sqlx::query_as("select state, last_error from job where id = $1")
        .bind(job.id)
        .fetch_one(&mut *c)
        .await?;
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(owner, Some(sam), "the move did not happen");
    let layers: Vec<String> = sqlx::query_scalar(
        "select encode(words_blob, 'hex') from ocr_run where document_id = $1 and words_blob is not null",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert!(!layers.is_empty(), "OCR wrote no layer: job {state} {error:?}");
    for sha in &layers {
        if let Err(err) = e.blobs.get_bytes(BlobOwner::Profile(sam), sha) {
            anyhow::bail!("an OCR word layer does not open for Sam, the scan's profile now: {err}");
        }
    }
    Ok(())
}

/// A scan that changes owner while OCR reads it, and the move's `blobs.drop_moved` job runs right
/// after the move, before the next page is read: the copies the job read from are gone for the pages
/// still to read. Every page is still read, as the profile the scan has now; none waits as
/// `ocr_failed`, and every layer opens for that profile. `from` None: the scan had no profile and is
/// assigned (OCR is queued only by an import, which waits for a profile, so the test queues it).
/// `lose_page_2`: the first reading of page 2, after the move, fails. The open file still serves the
/// other pages; page 2 is read again from the copy the new profile holds.
async fn moved_and_dropped_while_ocr_reads(from: Option<&str>, lose_page_2: bool) -> anyhow::Result<()> {
    use ownhealth_core::blobs::{BlobOwner, BlobStore};
    use ownhealth_core::documents::{DROP_MOVED_JOB, NewDocument, create_document};
    use sha2::{Digest, Sha256};
    let _turn = TURN.lock().await;
    let e = setup().await?;
    ownhealth_auth::household::register();
    let mut c = e.conn().await?;
    let ln = generate::labnorte_3p();
    let (pdf, _) = generate::render(&ln, None);
    let data = scan(&pdf);
    let sha = hex::encode(Sha256::digest(&data));
    let (doc, old) = match from {
        Some(slug) => {
            let doc = e.store(&mut c, &data, slug, "application/pdf", "scan.pdf").await?;
            let s = import_pdf_opts(
                &mut c,
                &e.blobs,
                doc,
                false,
                ImportOptions {
                    threshold: DEFAULT_THRESHOLD,
                    ocr: true,
                },
            )
            .await?;
            assert_eq!(s.reasons.get("ocr_queued"), Some(&1), "{s:?}");
            (doc, BlobOwner::Profile(e.fam.profile(slug)))
        }
        None => {
            let doc = create_document(
                &mut c,
                &NewDocument {
                    filename: Some("scan.pdf"),
                    pages: Some(3),
                    ..NewDocument::upload(e.fam.household_id, None, &sha, "application/pdf", data.len() as i64)
                },
            )
            .await?
            .id;
            assert_eq!(e.blobs.put_bytes(BlobOwner::Pending(doc), &data)?, sha);
            ownhealth_core::arrive::enqueue_ocr(&mut c, doc, &[1, 2, 3], "no_text_layer").await?;
            (doc, BlobOwner::Pending(doc))
        }
    };
    let sam = e.fam.profile("sam");
    // the reader moves the scan to Sam the first time it is called, commits the move, and runs the
    // drop job the move queued; the page it was called for was already read
    let read = text_reader(&pdf, 0.995, Arc::new(AtomicUsize::new(0)));
    let (pool, app, user, jobs) = (e.db.pool.clone(), e.blobs.clone(), e.fam.user("alex"), e.job_context());
    let handle = tokio::runtime::Handle::current();
    let once = Arc::new(std::sync::Once::new());
    let lose = AtomicBool::new(lose_page_2);
    let moving: Reader = Arc::new(move |rgb, w, h, dpi, page_no| {
        once.call_once(|| {
            handle
                .block_on(async {
                    let mut tx = pool.begin().await?;
                    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &app, doc, sam, user, None).await?;
                    tx.commit().await?;
                    let kinds = [DROP_MOVED_JOB.to_string()];
                    let job = ownhealth_core::jobs::run_one(&jobs, "core", Some(&kinds))
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("the move queued no drop job"))?;
                    let (state, error): (String, Option<String>) =
                        sqlx::query_as("select state, last_error from job where id = $1")
                            .bind(job.id)
                            .fetch_one(&pool)
                            .await?;
                    anyhow::ensure!(state == "done", "the drop job ended {state}: {error:?}");
                    anyhow::Ok(())
                })
                .expect("the move and its drop job");
        });
        if page_no == 2 && lose.swap(false, Ordering::SeqCst) {
            return Err(OcrError::Engine("page 2 unreadable once".into()));
        }
        read(rgb, w, h, dpi, page_no)
    });
    use_reader(Some((moving, "test-models".into())));
    let ctx = ownhealth_core::jobs::JobContext {
        blobs: BlobStore::for_settings(&e.settings)?,
        ..e.job_context()
    };
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    let ran = ownhealth_core::jobs::run_one(&ctx, "ocr", Some(&kinds)).await;
    use_reader(None);
    let job = ran?.ok_or_else(|| anyhow::anyhow!("no OCR job ran"))?;
    let (state_now, error): (String, Option<String>) =
        sqlx::query_as("select state, last_error from job where id = $1")
            .bind(job.id)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(state_now, "done", "{error:?}");
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(owner, Some(sam), "the move did not happen");
    assert!(
        e.blobs.get_bytes(old, &sha).is_err(),
        "the drop job left the copy the pages were read from"
    );
    let runs: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("select page_no, status, error from ocr_run where document_id = $1 order by page_no, id")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(
        runs.iter().map(|(p, s, _)| (*p, s.as_str())).collect::<Vec<_>>(),
        vec![(1, "done"), (2, "done"), (3, "done")],
        "every page is read once, as Sam: {runs:?}"
    );
    let failed: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and status = 'open' \
         and payload::text like '%ocr_failed%'",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(failed, 0, "no page waits as ocr_failed");
    assert_eq!(state(&mut c, doc).await?, "done");
    let layers: Vec<String> = sqlx::query_scalar(
        "select encode(words_blob, 'hex') from ocr_run where document_id = $1 and words_blob is not null",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(layers.len(), 3, "a layer per page");
    for sha in &layers {
        if let Err(err) = e.blobs.get_bytes(BlobOwner::Profile(sam), sha) {
            anyhow::bail!("an OCR word layer does not open for Sam, the scan's profile now: {err}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_moved_while_ocr_reads_it_reads_every_page_after_the_old_copies_go() -> anyhow::Result<()> {
    moved_and_dropped_while_ocr_reads(Some("alex"), false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_assigned_while_ocr_reads_it_reads_every_page_after_the_old_copies_go() -> anyhow::Result<()> {
    moved_and_dropped_while_ocr_reads(None, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_failed_while_the_scan_moved_is_read_again_for_the_new_profile() -> anyhow::Result<()> {
    moved_and_dropped_while_ocr_reads(Some("alex"), true).await
}

/// The files under `dir`, at any depth.
fn files_under(dir: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            out.extend(files_under(&path)?);
        } else {
            out.push(path);
        }
    }
    Ok(out)
}

/// The job reads the scan from the store once: with the file out of the store from page 1 until page 3
/// is read, pages 2 and 3 are read all the same. (The import after OCR reads the file again.)
#[tokio::test]
async fn a_scan_is_read_from_the_store_once_for_all_its_pages() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let doc = e
        .store(&mut c, &scan(&pdf), "alex", "application/pdf", "scan.pdf")
        .await?;
    // the new store holds one sealed file, the scan
    let files = files_under(&e.settings.blobs_path().join("enc"))?;
    assert_eq!(files.len(), 1, "{files:?}");
    let file = files[0].clone();
    let read = text_reader(&pdf, 0.995, Arc::new(AtomicUsize::new(0)));
    let aside = e.dir.path().join("scan-out-of-the-store");
    let hiding: Reader = Arc::new(move |rgb, w, h, dpi, page_no| {
        let moved = match page_no {
            1 => std::fs::rename(&file, &aside),
            3 => std::fs::rename(&aside, &file),
            _ => Ok(()),
        };
        moved.map_err(|e| OcrError::Engine(e.to_string()))?;
        read(rgb, w, h, dpi, page_no)
    });
    use_reader(Some((hiding, "test-models".into())));
    let out = ownhealth_ocr::ocr_document(&e.job_context(), doc, &[1, 2, 3]).await;
    use_reader(None);
    let out = out.map_err(|e| anyhow::anyhow!("the job needed the file again before page 3: {e}"))?;
    let runs: Vec<(i32, String, Option<String>)> =
        sqlx::query_as("select page_no, status, error from ocr_run where document_id = $1 order by page_no")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(
        runs.iter().map(|(p, s, _)| (*p, s.as_str())).collect::<Vec<_>>(),
        vec![(1, "done"), (2, "done"), (3, "done")],
        "{runs:?}"
    );
    assert_eq!(out["pages_read"], 3, "{out}");
    Ok(())
}

// ---------------------------------------------- the files of a page read again ----

const TEXT_ONLY: ImportOptions = ImportOptions {
    threshold: DEFAULT_THRESHOLD,
    ocr: false,
};

/// The word layer files the pages of `doc` name, each once.
async fn page_layers(c: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select distinct encode(words_blob, 'hex') from document_page \
         where document_id = $1 and words_blob is not null order by 1",
    )
    .bind(doc)
    .fetch_all(c)
    .await?)
}

/// Page 1 of `doc` as an earlier reading left it: it names a layer with other words. Returns that file.
async fn read_before_with_other_words(e: &Env, c: &mut PgConnection, doc: Uuid) -> anyhow::Result<String> {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};
    let layer = br#"{"engine": "earlier", "width": 595.0, "height": 842.0, "words": []}"#;
    let sha = e.blobs.put_bytes(BlobOwner::Profile(e.fam.profile("alex")), layer)?;
    let pages = sqlx::query("update document_page set words_blob = $2 where document_id = $1 and page_no = 1")
        .bind(doc)
        .bind(sha256_hex_to_bytes(&sha)?)
        .execute(c)
        .await?;
    assert_eq!(pages.rows_affected(), 1);
    Ok(sha)
}

/// How many files the store holds, the temporary ones left out.
fn stored_files(e: &Env) -> anyhow::Result<usize> {
    let root = e.settings.blobs_path();
    let mut folders = vec![root.clone()];
    let mut files = 0;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                files += 1;
            } else if entry.path() != root.join("tmp") {
                folders.push(entry.path());
            }
        }
    }
    Ok(files)
}

async fn queued_removals(c: &mut PgConnection) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from job where kind = $1 and state = 'queued'")
            .bind(ownhealth_core::blobs::REMOVE_UPLOAD_JOB)
            .fetch_one(c)
            .await?,
    )
}

/// Run the due removals, as the worker does.
async fn run_removals(e: &Env) -> anyhow::Result<()> {
    ownhealth_auth::household::register();
    let kinds = [ownhealth_core::blobs::REMOVE_UPLOAD_JOB.to_string()];
    while ownhealth_core::jobs::run_one(&e.job_context(), "core", Some(&kinds))
        .await?
        .is_some()
    {}
    Ok(())
}

/// A scan's pages are stored without words first, and OCR then reads them: the first layers go.
#[tokio::test]
async fn a_scan_read_by_ocr_leaves_no_old_page_file_behind() -> anyhow::Result<()> {
    use ownhealth_core::blobs::BlobOwner;
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    reader_on(&pdf, 0.995);
    let doc = e.store_pdf(&mut c, &scan(&pdf), "scan.pdf").await?;
    let with_ocr = ImportOptions { ocr: true, ..TEXT_ONLY };
    import_pdf_opts(&mut c, &e.blobs, doc, false, with_ocr).await?;
    let first = page_layers(&mut c, doc).await?;
    assert!(!first.is_empty(), "the scan's pages were stored without a layer");
    run_ocr_queue(&e).await?;
    use_reader(None);
    let now = page_layers(&mut c, doc).await?;
    assert!(now.iter().all(|sha| !first.contains(sha)), "OCR read no other words");
    let files = stored_files(&e)?;
    run_removals(&e).await?;
    let owner = BlobOwner::Profile(e.fam.profile("alex"));
    for sha in &first {
        assert!(!e.blobs.exists(owner, sha), "an old page file stayed");
    }
    for sha in &now {
        assert!(e.blobs.exists(owner, sha), "a page lost the file it names");
    }
    assert_eq!(stored_files(&e)?, files - first.len(), "only the old page files go");
    Ok(())
}

/// Two scans whose pages have one size share one layer without words. OCR of the first queues nothing
/// for it, as the second still names it. OCR of the second queues one removal, and the file goes.
#[tokio::test]
async fn the_last_scan_that_names_a_shared_page_file_queues_its_removal() -> anyhow::Result<()> {
    use ownhealth_core::blobs::BlobOwner;
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let owner = BlobOwner::Profile(e.fam.profile("alex"));
    let kinds = [ownhealth_core::arrive::OCR_JOB.to_string()];
    let with_ocr = ImportOptions { ocr: true, ..TEXT_ONLY };
    let (first, _) = generate::render(&generate::labnorte_3p(), None);
    let (second, _) = generate::render(&generate::layouts()[0], None);
    let mut docs = Vec::new();
    for (pdf, name) in [(&first, "first.pdf"), (&second, "second.pdf")] {
        let doc = e.store_pdf(&mut c, &scan(pdf), name).await?;
        import_pdf_opts(&mut c, &e.blobs, doc, false, with_ocr).await?;
        docs.push(doc);
    }
    let shared = page_layers(&mut c, docs[0]).await?;
    assert_eq!(shared.len(), 1, "the first scan's pages have more than one size");
    assert_eq!(page_layers(&mut c, docs[1]).await?, shared, "the scans share no layer");

    for (pdf, doc, removals) in [(&first, docs[0], 0), (&second, docs[1], 1)] {
        reader_on(pdf, 0.995);
        let ran = ownhealth_core::jobs::run_one(&e.job_context(), "ocr", Some(&kinds)).await?;
        assert!(ran.is_some(), "no OCR job was due");
        assert_eq!(state(&mut c, doc).await?, "done");
        assert!(
            !page_layers(&mut c, doc).await?.contains(&shared[0]),
            "OCR read no other words"
        );
        assert_eq!(queued_removals(&mut c).await?, removals);
        assert!(
            e.blobs.exists(owner, &shared[0]),
            "the file went before its removal ran"
        );
    }
    use_reader(None);
    run_removals(&e).await?;
    assert!(!e.blobs.exists(owner, &shared[0]), "the shared page file stayed");
    for doc in docs {
        for sha in page_layers(&mut c, doc).await? {
            assert!(e.blobs.exists(owner, &sha), "a page lost the file it names");
        }
    }
    Ok(())
}

/// The old file of a page read again stays while another row names it, and goes when none does. While
/// another page names it, nothing is queued.
#[tokio::test]
async fn an_old_page_file_goes_only_when_no_row_names_it() -> anyhow::Result<()> {
    use ownhealth_core::blobs::{BlobOwner, sha256_hex_to_bytes};
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let owner = BlobOwner::Profile(e.fam.profile("alex"));
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    import_pdf_opts(&mut c, &e.blobs, doc, false, TEXT_ONLY).await?;
    let layers = page_layers(&mut c, doc).await?;
    let other = e
        .store_pdf(&mut c, b"%PDF-1.4 another synthetic report", "other.pdf")
        .await?;
    let run = "insert into ocr_run (document_id, page_no, engine, engine_version, models_sha256, status, words_blob) \
               values ($1, 1, 'earlier', '1', 'test-models', 'done', $2)";
    let page = "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, words_blob) \
                values ($1, 1, 595, 842, true, $2)";
    for (names_it, on, forget, removals) in [
        (Some(run), doc, "delete from ocr_run where document_id = $1", 1),
        (Some(page), other, "delete from document_page where document_id = $1", 0),
        (None, other, "", 1),
    ] {
        let old = read_before_with_other_words(&e, &mut c, doc).await?;
        if let Some(sql) = names_it {
            sqlx::query(sql)
                .bind(on)
                .bind(sha256_hex_to_bytes(&old)?)
                .execute(&mut *c)
                .await?;
        }
        import_pdf_opts(&mut c, &e.blobs, doc, true, TEXT_ONLY).await?;
        assert_eq!(queued_removals(&mut c).await?, removals, "named by: {names_it:?}");
        run_removals(&e).await?;
        assert_eq!(page_layers(&mut c, doc).await?, layers, "the page was not read again");
        assert_eq!(
            e.blobs.exists(owner, &old),
            names_it.is_some(),
            "named by: {names_it:?}"
        );
        for sha in &layers {
            assert!(e.blobs.exists(owner, sha), "a page lost the file it names");
        }
        if names_it.is_some() {
            sqlx::query(forget).bind(on).execute(&mut *c).await?;
        }
    }
    Ok(())
}

/// A page read again with the same words names the same file: nothing is queued and every file stays.
#[tokio::test]
async fn a_page_read_again_with_the_same_words_keeps_its_file() -> anyhow::Result<()> {
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    import_pdf_opts(&mut c, &e.blobs, doc, false, TEXT_ONLY).await?;
    let (layers, files) = (page_layers(&mut c, doc).await?, stored_files(&e)?);
    assert!(!layers.is_empty());
    import_pdf_opts(&mut c, &e.blobs, doc, true, TEXT_ONLY).await?;
    assert_eq!(
        queued_removals(&mut c).await?,
        0,
        "a file still in use was queued for removal"
    );
    run_removals(&e).await?;
    assert_eq!(page_layers(&mut c, doc).await?, layers);
    assert_eq!(stored_files(&e)?, files);
    Ok(())
}

/// A reading that rolls back queues nothing and its page keeps the old file. While a backup copies the
/// files the removal waits, and it runs after the copy.
#[tokio::test]
async fn an_old_page_file_survives_a_rollback_and_a_running_backup() -> anyhow::Result<()> {
    use ownhealth_core::blobs::{BlobOwner, REMOVE_UPLOAD_JOB, end_copy, hold_for_copy};
    let _turn = TURN.lock().await;
    let e = setup().await?;
    let mut c = e.conn().await?;
    let owner = BlobOwner::Profile(e.fam.profile("alex"));
    let (pdf, _) = generate::render(&generate::labnorte_3p(), None);
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    import_pdf_opts(&mut c, &e.blobs, doc, false, TEXT_ONLY).await?;
    let old = read_before_with_other_words(&e, &mut c, doc).await?;

    let mut tx = e.db.pool.begin().await?;
    import_pdf_opts(&mut tx, &e.blobs, doc, true, TEXT_ONLY).await?;
    assert_eq!(
        queued_removals(&mut tx).await?,
        1,
        "the replaced file is queued with the new page"
    );
    tx.rollback().await?;
    assert_eq!(queued_removals(&mut c).await?, 0, "the removal outlived its rollback");
    run_removals(&e).await?;
    assert!(page_layers(&mut c, doc).await?.contains(&old));
    assert!(e.blobs.exists(owner, &old), "the page lost the file it names");

    import_pdf_opts(&mut c, &e.blobs, doc, true, TEXT_ONLY).await?;
    let mut backup = e.conn().await?;
    hold_for_copy(&mut backup).await?;
    let during = run_removals(&e).await;
    let kept = e.blobs.exists(owner, &old);
    end_copy(&mut backup).await?;
    during?;
    assert!(kept, "the file went while a backup copied");
    assert_eq!(queued_removals(&mut c).await?, 1, "the removal does not run again");
    sqlx::query("update job set run_after = now() where kind = $1")
        .bind(REMOVE_UPLOAD_JOB)
        .execute(&mut *c)
        .await?;
    run_removals(&e).await?;
    assert!(!e.blobs.exists(owner, &old), "the file stayed after the backup");
    Ok(())
}
