//! `import_pdf` and the corrections around it (`ingest/pdf/__init__.py`): pages, guesses, candidate
//! rows, draw grouping, amended reports, pending documents, and moving a document to another profile.

use std::collections::{BTreeSet, HashMap};
use std::sync::RwLock;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::{Check, DEFAULT_THRESHOLD, MIN_THRESHOLD, auto_accept, failed_reasons};
use ownhealth_core::archive::PrintedTiming;
use ownhealth_core::arrive::{enqueue_ocr, set_ocr_state};
use ownhealth_core::blobs::{BlobOwner, BlobStore, sha256_hex_to_bytes};
use ownhealth_core::dedup::{
    NearDuplicate, ObservationMatch, find_near_duplicate, flag_near_duplicate, link_observation, lock_live_observation,
    match_observation, match_observations, simhash64, store_page_fingerprint,
};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::lock_set::lock_record_writers;
use ownhealth_core::observations::{
    CommitOptions, EffectivePrecision, ObservationIn, confirm_observation, get_observation, keep_labels,
    only_derived_again, supersede_observation_with_options,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src, region_label};
use ownhealth_core::review::{
    CandidateIn, DATE_READ_IN, ReviewItem, ReviewItemIn, STORED_MATCHES, create_extraction_run, create_item, dismiss,
    finish_extraction_run, payload_precision, put_precision, submit_archive_candidate, submit_candidate,
};
use ownhealth_core::review_locks::DocumentState;
use ownhealth_core::{Error, Result};
use ownhealth_ingest_structured::retract::{WithdrawOp, withdraws_cycle_records};
use ownhealth_normalize::{Normalized, ResolveQuery, RowIn};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use crate::classify::{DateOrder, HouseholdMember, PrintedClock, fold, identity_match_in_household, name_tokens};
use crate::extract::{Extraction, extract, extract_model};
use crate::pages::page_phashes;
use crate::tables::Row;
use crate::textlayer::{ENGINE, ENGINE_VERSION, PageModel, PdfModel, UNCERTAIN_VISIBILITY, injection_hits, read_pdf};

const GROUND_PAD: f64 = 4.0;

fn fts_config(lang: Option<&str>) -> &'static str {
    match lang {
        Some("es") => "spanish",
        Some("en") => "english",
        Some("de") => "german",
        Some("fr") => "french",
        _ => "simple",
    }
}

// ------------------------------------------------------------- normalizer ----

/// Lane A's `normalize_pdf_row`, or a stand-in (the synthetic eval and lane B's tests use the
/// catalog-based one of `fixtures/labslips`, as the Python tests monkeypatched it).
pub type Normalizer = for<'c> fn(&'c mut PgConnection, &'c RowIn<'c>) -> BoxFuture<'c, Result<Normalized>>;

fn lane_a<'c>(conn: &'c mut PgConnection, row: &'c RowIn<'c>) -> BoxFuture<'c, Result<Normalized>> {
    Box::pin(ownhealth_normalize::normalize_pdf_row(conn, row))
}

static NORMALIZER: RwLock<Option<Normalizer>> = RwLock::new(None);

/// Replace lane A's normalizer for this process (tests and the eval only).
pub fn use_normalizer(n: Option<Normalizer>) {
    if let Ok(mut g) = NORMALIZER.write() {
        *g = n;
    }
}

/// Every accepted result a row matches, as the normalizer in use compares it: a stand-in compares with none.
async fn normalizer_matches(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Vec<Check>> {
    let stand_in = NORMALIZER.read().is_ok_and(|g| g.is_some());
    if stand_in {
        return Ok(Vec::new());
    }
    ownhealth_normalize::pdf_row_matches(conn, row).await
}

fn normalizer() -> Normalizer {
    NORMALIZER.read().ok().and_then(|g| *g).unwrap_or(lane_a)
}

// ---------------------------------------------------------------- retract ----

/// `ingest/retract.py retract_document_facts(conn, document_id, reason)`, lane C's.
pub use ownhealth_ingest_structured::retract::retract_locked_document_facts;

// ------------------------------------------------------------------ import ----

struct Doc {
    id: Uuid,
    household_id: Uuid,
    profile_id: Option<Uuid>,
    status: String,
    mime: String,
    blob_sha256: Vec<u8>,
    doc_type: Option<String>,
    created_at: DateTime<Utc>,
    /// The locked original of an email PDF (`flags.encrypted`); its unlocked copy is the one read.
    encrypted: bool,
    reviewed_ingest: bool,
    archive_source: bool,
    /// The date order a person chose for this document's printed dates (#438), which every later
    /// import keeps.
    date_order: Option<DateOrder>,
}

async fn get_document(conn: &mut PgConnection, document_id: Uuid) -> Result<Option<Doc>> {
    let row = sqlx::query(
        "select id, household_id, profile_id, status, mime, blob_sha256, doc_type, created_at, \
         coalesce(flags->>'encrypted' = 'true', false) as encrypted, \
         coalesce(flags->'reviewed_ingest' = 'true'::jsonb, false) as reviewed_ingest, \
         coalesce(flags->'archive_source' = 'true'::jsonb, false) as archive_source, \
         flags->'date_order'->>'chosen' as date_order from document where id = $1",
    )
    .bind(document_id)
    .fetch_optional(conn)
    .await?;
    row.map(|r| -> Result<Doc> {
        Ok(Doc {
            id: r.try_get("id")?,
            household_id: r.try_get("household_id")?,
            profile_id: r.try_get("profile_id")?,
            status: r.try_get("status")?,
            mime: r.try_get("mime")?,
            blob_sha256: r.try_get("blob_sha256")?,
            doc_type: r.try_get("doc_type")?,
            created_at: r.try_get("created_at")?,
            encrypted: r.try_get("encrypted")?,
            reviewed_ingest: r.try_get("reviewed_ingest")?,
            archive_source: r.try_get("archive_source")?,
            date_order: r
                .try_get::<Option<String>, _>("date_order")?
                .as_deref()
                .and_then(DateOrder::parse),
        })
    })
    .transpose()
}

struct Profile {
    id: Uuid,
    household_id: Uuid,
    display_name: String,
    birth_date: Option<chrono::NaiveDate>,
    country: Option<String>,
}

/// One stored PDF or image -> pages, guesses, candidate rows (threshold: the default 0.95).
pub async fn import_pdf(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    force: bool,
) -> Result<ImportSummary> {
    import_pdf_with(conn, blobs, document_id, force, DEFAULT_THRESHOLD).await
}

/// `import_pdf` with the auto-accept threshold of the settings (OCR off).
pub async fn import_pdf_with(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    force: bool,
    threshold: f64,
) -> Result<ImportSummary> {
    import_pdf_opts(conn, blobs, document_id, force, ImportOptions { threshold, ocr: false }).await
}

/// How `import.pdf` runs: the auto-accept threshold, and whether the `ocr` compose profile is on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImportOptions {
    pub threshold: f64,
    /// On: pages without a text layer (and images) go to the `ocr` queue (`ocr.document`, lane C).
    /// Off: they wait as one `pending_document` item, and `document.ocr_state` is `off`.
    pub ocr: bool,
}

/// The import itself. An unknown document is `Error::NotFound` (the job handler makes it a permanent
/// failure).
pub async fn import_pdf_opts(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    force: bool,
    opts: ImportOptions,
) -> Result<ImportSummary> {
    import_inner(conn, blobs, document_id, force, opts, None).await
}

/// Lane C's checks on one OCR row before it is routed: extra checks (grounding on the OCR word
/// layer) and a cap on the row confidence (the recognizer's confidence in the row's words).
pub type OcrRowCheck = Box<dyn Fn(&Row, &ObservationIn) -> (Vec<Check>, f64) + Send + Sync>;

/// Pages lane C read with OCR (ingestion.md 6). They take the place of the document's pages of the
/// same number and run through the same extraction as a text layer; only their rows are routed, as
/// `ocr_template` / `ocr_rules`, with `check` added. Each page model has `text_layer_ok` set (its words
/// are readable); the stored page keeps `text_layer_ok = false` and gets `word_layer = 'ocr'`.
pub struct OcrPages {
    pub pages: Vec<PageModel>,
    pub engine: String,
    pub engine_version: String,
    pub check: OcrRowCheck,
}

/// Route the rows of pages read by OCR (the `ocr.document` job, lane C). The job hands over only pages
/// not read since they were last stored (`word_layer <> 'ocr'`), so an earlier OCR run of the same
/// document does not stop this one: after a move to another profile or a re-upload, the forced
/// `import.pdf` stores the pages again and their rows are routed again for the document as it is now.
/// An OCR page with no readable table waits as one `pending_document` item (`why = "no_table"`).
pub async fn import_ocr(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    ocr: &OcrPages,
    threshold: f64,
) -> Result<ImportSummary> {
    import_inner(
        conn,
        blobs,
        document_id,
        false,
        ImportOptions { threshold, ocr: true },
        Some(ocr),
    )
    .await
}

/// The import in a transaction of its own: a savepoint under the job's transaction, a transaction under
/// a bare connection (tests, tools). Its locks hold until its writes are done either way.
async fn import_inner(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    force: bool,
    opts: ImportOptions,
    ocr_in: Option<&OcrPages>,
) -> Result<ImportSummary> {
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    match import_locked(&mut tx, blobs, document_id, force, opts, ocr_in).await {
        Ok(summary) => {
            tx.commit().await?;
            Ok(summary)
        }
        Err(e) => {
            tx.rollback().await?;
            Err(e)
        }
    }
}

async fn import_locked(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    force: bool,
    opts: ImportOptions,
    ocr_in: Option<&OcrPages>,
) -> Result<ImportSummary> {
    let threshold = opts.threshold.max(MIN_THRESHOLD);
    ownhealth_core::review_locks::lock_document_for_change(conn, document_id, None).await?;
    let doc = get_document(&mut *conn, document_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("document {document_id} not found")))?;
    let mut summary = ImportSummary::new(document_id.to_string());
    let Some(profile_id) = doc.profile_id.filter(|_| doc.status == "active") else {
        summary.reasons.insert("not_assigned_or_retracted".into(), 1);
        return Ok(summary);
    };
    if doc.encrypted {
        // a locked original is kept as received and never read; its unlocked copy is imported
        summary.reasons.insert("encrypted_original".into(), 1);
        return Ok(summary);
    }
    // an OCR pass is never skipped here: the job reads only pages not read since they were stored
    let read_before = was_read(&mut *conn, document_id).await?;
    if read_before && !force && ocr_in.is_none() {
        summary.reasons.insert("already_imported".into(), 1);
        return Ok(summary);
    }
    ownhealth_core::review_locks::hold_names_of_document(&mut *conn, document_id).await?;
    let data = blobs.get_bytes(BlobOwner::Profile(profile_id), &hex::encode(&doc.blob_sha256))?;
    if doc.mime != "application/pdf" && ocr_in.is_none() {
        if opts.ocr {
            if force {
                // a moved or re-uploaded photo is read again: the OCR job skips a page it already read
                sqlx::query("update document_page set word_layer = 'none' where document_id = $1")
                    .bind(doc.id)
                    .execute(&mut *conn)
                    .await?;
            }
            enqueue_ocr(&mut *conn, doc.id, &[1], "image").await?;
            summary.reasons.insert("ocr_queued".into(), 1);
            return Ok(summary);
        }
        set_ocr_state(&mut *conn, doc.id, "off").await?;
        pending_document(&mut *conn, &doc, &[1], "image").await?;
        summary.queued += 1;
        summary.reasons.insert("pending_document".into(), 1);
        return Ok(summary);
    }

    let pdf = doc.mime == "application/pdf";
    let mut ext = tokio_blocking_extract(data, pdf, ocr_in.map(|o| o.pages.clone())).await?;
    let uncertain_visibility = ext.pdf.has_uncertain_visibility();
    let ocr_set: BTreeSet<i32> = ocr_in.map_or_else(BTreeSet::new, |o| o.pages.iter().map(|p| p.page_no).collect());
    let r = sqlx::query("select id, household_id, display_name, birth_date, country from profile where id = $1")
        .bind(profile_id)
        .fetch_one(&mut *conn)
        .await?;
    let profile = Profile {
        id: r.try_get("id")?,
        household_id: r.try_get("household_id")?,
        display_name: r.try_get("display_name")?,
        birth_date: r.try_get("birth_date")?,
        country: r.try_get("country")?,
    };
    // #438: `11/03/2026` is 3 November on a US report and 11 March on a Spanish one. An order a
    // person chose for this document wins; whether the page itself left it unclear is kept.
    for cls in std::iter::once(&mut ext.cls).chain(ext.trusted_cls.as_mut()) {
        cls.settle_date_order(profile.birth_date, profile.country.as_deref());
    }
    let unclear_on_page = ext.cls.date_order_unclear;
    if let Some(order) = doc.date_order {
        for cls in std::iter::once(&mut ext.cls).chain(ext.trusted_cls.as_mut()) {
            cls.read_dates_in(order);
            cls.date_order_unclear = false;
        }
    }
    let date_order_flag = crate::date_order::flag(&ext.cls, unclear_on_page, doc.date_order);
    store_pages(&mut *conn, blobs, &profile, document_id, &ext, ocr_in).await?;
    let near = if doc.reviewed_ingest {
        None
    } else {
        near_duplicate(&mut *conn, blobs, &doc).await?
    };
    let cls = &ext.cls;
    let household_rows = if doc.reviewed_ingest {
        Vec::new()
    } else {
        sqlx::query("select id, display_name, birth_date from profile where household_id = $1")
            .bind(profile.household_id)
            .fetch_all(&mut *conn)
            .await?
    };
    let members: Vec<(Uuid, String, Option<chrono::NaiveDate>)> = household_rows
        .into_iter()
        .map(|r| Ok((r.try_get("id")?, r.try_get("display_name")?, r.try_get("birth_date")?)))
        .collect::<sqlx::Result<_>>()?;
    let others: Vec<HouseholdMember<'_>> = members
        .iter()
        .filter(|(id, _, _)| *id != profile.id)
        .map(|(_, name, birth)| HouseholdMember {
            display_name: name,
            birth_date: *birth,
        })
        .collect();
    let page_lines: Vec<String> = ext
        .pdf
        .pages
        .iter()
        .flat_map(|p| p.text(true).lines().map(String::from).collect::<Vec<_>>())
        .collect();
    let identity = identity_match_in_household(
        &page_lines,
        cls.patient_name.as_deref(),
        cls.birth_date,
        &profile.display_name,
        profile.birth_date,
        &others,
    );
    let identity = if uncertain_visibility && identity == "matched" {
        "hinted"
    } else {
        identity
    };
    let guess = if identity != "matched" {
        guess_profile(&members, &page_lines, &ext)
    } else {
        None
    };
    let sample_hash = cls
        .sample_id
        .as_deref()
        .map(|s| hex::encode(Sha256::digest(fold(s).as_bytes()))[..16].to_string());
    update_document(
        &mut *conn,
        &doc,
        &ext,
        identity,
        guess,
        sample_hash.as_deref(),
        date_order_flag,
    )
    .await?;
    if let Some(g) = guess
        && g != profile.id
        && (ocr_in.is_none() || !has_open_item(&mut *conn, doc.id, "document_identity").await?)
    {
        identity_item(&mut *conn, &doc, g).await?;
        summary.queued += 1;
    }

    let lab = cls.doc_type == "lab_report";
    let mut results: Vec<_> = if lab {
        ext.rows_with_locale("result").collect()
    } else {
        Vec::new()
    };
    if ocr_in.is_some() {
        // the OCR pass routes only the pages it read; the text-layer pass routed the others
        results.retain(|(_, r, _)| ocr_set.contains(&r.page_no));
        let unread: Vec<i32> = ext
            .no_table_pages
            .iter()
            .copied()
            .filter(|p| ocr_set.contains(p))
            .collect();
        // a scan whose words hold no table waits, lab report or not: with OCR off it would have waited
        if !unread.is_empty() {
            pending_document(&mut *conn, &doc, &unread, "no_table").await?;
            summary.queued += 1;
            summary.reasons.insert("pending_document".into(), 1);
        }
    } else {
        // The text-layer pass. Pages without a text layer go to OCR when the profile is on; otherwise
        // they wait with the lab pages whose table nobody could read. The OCR pass never routes these
        // again: the text pass did, and the job files the pages OCR could not read as `ocr_failed`.
        let ocr_pages = opts.ocr && !ext.pending_pages.is_empty();
        if ocr_pages {
            enqueue_ocr(&mut *conn, doc.id, &ext.pending_pages, "no_text_layer").await?;
            summary.reasons.insert("ocr_queued".into(), 1);
        } else if !ext.pending_pages.is_empty() {
            set_ocr_state(&mut *conn, doc.id, "off").await?;
        }
        let mut unread = if ocr_pages {
            Vec::new()
        } else {
            ext.pending_pages.clone()
        };
        if lab {
            unread.extend(&ext.no_table_pages);
        }
        if !unread.is_empty() {
            let why = if ocr_pages || ext.pending_pages.is_empty() {
                "no_table"
            } else {
                "no_text_layer"
            };
            pending_document(&mut *conn, &doc, &unread, why).await?;
            summary.queued += 1;
            summary.reasons.insert("pending_document".into(), 1);
        }
    }
    let empty = results.is_empty() && ext.pending().is_empty();
    if empty {
        flag_near(&mut *conn, &doc, near.as_ref(), &mut summary).await?;
        if !read_before {
            return Ok(summary);
        }
    }

    let config_hash = ext.config_hash();
    let run_id = create_extraction_run(
        &mut *conn,
        document_id,
        ext.extractor(),
        ext.extractor_version(),
        &config_hash,
        Some(ocr_in.map_or(ENGINE, |o| o.engine.as_str())),
        Some(ocr_in.map_or(ENGINE_VERSION, |o| o.engine_version.as_str())),
    )
    .await?;
    summary.run = Some(run_id);
    if empty {
        // The report has the time and the separators of this reading now ([`update_document`]), and its rows are of an
        // earlier one. The run says so (#632).
        finish_extraction_run(&mut *conn, run_id, "done", None).await?;
        return Ok(summary);
    }
    let (effective_at, date_check, date_flags) = effective_at(&ext, &profile);
    // what the dates check found, for the person who picks the date (#453); gone once it passes. The
    // day a person picked for the report (`chosen`, with the rows they accepted on it) stays, as the
    // collection date `update_document` kept for it
    sqlx::query(
        "update document set flags = (flags - 'dates') || case when flags->'dates' ? 'chosen' \
         then jsonb_build_object('dates', coalesce($1::jsonb->'dates', '{}'::jsonb) \
           || jsonb_build_object('chosen', flags->'dates'->'chosen')) else $1::jsonb end where id = $2",
    )
    .bind(date_flags.map_or_else(|| json!({}), |d| json!({"dates": d})))
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    let date_read_in = crate::date_order::read_in(&ext.cls);
    let report_key = report_key(&ext, sample_hash.as_deref(), document_id);
    let provider = ext.template.as_ref().map(|t| t.provider_name.clone());
    let (effective_precision, timing) = printed_timing(&ext.cls);
    let time_known = timing == PrintedTiming::Exact;
    let pages: HashMap<i32, &PageModel> = ext.pdf.pages.iter().map(|p| (p.page_no, p)).collect();
    let normalize = normalizer();

    struct NormalizedRow<'a> {
        allowance: &'static str,
        trusted_for_edition: bool,
        row_conf: f64,
        row: &'a Row,
        input: RowIn<'a>,
        observation: ObservationIn,
        checks: Vec<Check>,
    }

    let mut normalized = Vec::new();
    for (table, row, locale) in &results {
        let spec = &table.spec;
        let row_in = RowIn {
            profile_id: profile.id,
            printed_name: row.text("name"),
            printed_value: row.text("value"),
            printed_unit: Some(row.text("unit")).filter(|s| !s.is_empty()),
            printed_range: Some(row.text("ref_range")).filter(|s| !s.is_empty()),
            printed_flag: Some(row.text("flag")).filter(|s| !s.is_empty()),
            timing: ownhealth_core::observations::EffectiveTiming::new(effective_at, effective_precision),
            lang: locale,
            specimen: row.specimen.as_deref(),
            provider: provider.as_deref(),
            loinc: None,
            method: None,
            document_id: Some(document_id),
        };
        let n = normalize(&mut *conn, &row_in).await?;
        let obs = ObservationIn {
            report_key: Some(report_key.clone()),
            document_id: Some(document_id),
            ..n.observation
        };
        let mut checks = n.checks;
        if let Some(check) = table.separator_check(row, ext.locale())
            && !checks.iter().any(|existing| existing.reason == check.reason)
        {
            checks.push(check);
        }
        if doc.reviewed_ingest {
            checks.retain(|check| !matches!(check.name.as_str(), "duplicate" | "conflict"));
        }
        if let Some(page) = pages.get(&row.page_no) {
            checks.extend(row_checks(row, page, uncertain_visibility));
        }
        checks.push(date_check.clone());
        let mut row_conf = row.conf(spec.prior);
        if let Some(o) = ocr_in {
            let (more, cap) = (o.check)(row, &obs);
            checks.extend(more);
            row_conf = row_conf.min(cap);
        }
        let allowance = match (ocr_in.is_some(), spec.prior >= 1.0) {
            (false, true) => "template_text",
            (false, false) => "rules_text",
            (true, true) => "ocr_template",
            (true, false) => "ocr_rules",
        };
        // Same-day duplicates and conflicts are expected between editions. All other evidence
        // must pass before an analyte can identify or silently confirm an earlier edition.
        let trusted_for_edition = auto_accept(row_conf, &[], allowance, identity, threshold).auto
            && checks
                .iter()
                .all(|check| check.ok || matches!(check.name.as_str(), "duplicate" | "conflict"));
        normalized.push(NormalizedRow {
            allowance,
            trusted_for_edition,
            row_conf,
            row,
            input: row_in,
            observation: obs,
            checks,
        });
    }

    let groups: BTreeSet<String> = normalized
        .iter()
        .filter(|result| result.trusted_for_edition)
        .map(|result| result.observation.alias_group.clone())
        .collect();
    // A reviewed intake describes the submitted file. Earlier editions and near matches can
    // otherwise expose a value, document or profile outside the permissions of that review.
    let can_match_editions = !doc.reviewed_ingest && identity == "matched" && cls.collected_at.is_some();
    let copies = if can_match_editions {
        matching_copies(
            &mut *conn,
            &doc,
            profile_id,
            &ext,
            sample_hash.as_deref(),
            &effective_at,
        )
        .await?
    } else {
        Vec::new()
    };
    let editions_of = if can_match_editions && copies.is_empty() {
        earlier_editions(
            &mut *conn,
            &doc,
            profile_id,
            sample_hash.as_deref(),
            &effective_at,
            &groups,
        )
        .await?
    } else {
        EarlierEditions::default()
    };
    // an edition of an earlier report is linked row by row below; only a document nothing else
    // recognised gets the "probably the same as" review
    if editions_of.ordinary.is_none() && copies.is_empty() {
        flag_near(&mut *conn, &doc, near.as_ref(), &mut summary).await?;
    }
    if let Some((e, EditionMatch::Sample | EditionMatch::Overlap)) = editions_of.ordinary {
        ownhealth_core::review_locks::hold_named_document(&mut *conn, e).await?;
        sqlx::query("update document set supersedes_document = $1 where id = $2")
            .bind(e)
            .bind(document_id)
            .execute(&mut *conn)
            .await?;
    }
    // the person's turn, before the first stored result is locked: each report names results in the order of its own page
    lock_record_writers(&mut *conn, profile_id, &["observation"]).await?;
    let copy_rows = if copies.is_empty() {
        None
    } else {
        Some(copy_observations(&mut *conn, &copies, &config_hash).await?)
    };
    let old_rows = edition_results(&mut *conn, &editions_of).await?;
    let provisional = cls.report_status == "preliminary";
    let mut confirmed = BTreeSet::new();

    for NormalizedRow {
        allowance,
        trusted_for_edition,
        row_conf,
        row,
        input,
        observation,
        checks,
    } in normalized
    {
        let mut cand = CandidateIn {
            page_no: row.page_no,
            bbox: row.bbox(),
            cells: row.cells.as_dict(),
            row_conf,
            observation,
            effective_precision,
            checks,
        };
        if doc.reviewed_ingest || doc.archive_source {
            let result = if doc.archive_source {
                submit_archive_candidate(&mut *conn, run_id, &cand, identity, threshold, provisional, timing).await?
            } else {
                submit_candidate(&mut *conn, run_id, &cand, "agent", identity, threshold, provisional).await?
            };
            keep_date_read_in(&mut *conn, result.review_item_id, date_read_in).await?;
            if !doc.reviewed_ingest {
                // an archive row is compared here only by the normalizer
                let others = normalizer_matches(&mut *conn, &input).await?;
                let matches = stored_matches(Vec::new(), &[], &cand.observation, others, Vec::new(), &cand.checks);
                keep_matches(&mut *conn, result.review_item_id, &matches).await?;
            }
            summary.queued += 1;
            for reason in &result.reasons {
                bump(&mut summary, reason);
            }
            continue;
        }
        // what the earlier edition holds for this row, each result on its own ([`stored_matches`])
        let mut editions = Vec::new();
        // a stored copy was read under earlier date rules: link to it only when today's dates check
        // passes too, else the row waits for a person like any other
        let dates_ok = date_check.ok;
        if let Some(copy_rows) = &copy_rows {
            let bbox = cand.bbox.map(|coordinate| coordinate as f32);
            let stored = copy_rows
                .iter()
                .find(|(page_no, bounds, _)| *page_no == cand.page_no && bounds.as_slice() == bbox);
            if let Some((_, _, observation_id)) = stored
                && dates_ok
            {
                if link_confirmed_row(&mut *conn, run_id, document_id, &cand, *observation_id).await? {
                    summary.skipped += 1;
                    bump(&mut summary, "identical_in_earlier_edition");
                    continue;
                }
                // the stored row was replaced while this document was read, or a later report holds it: a person decides
                hold_beside(&mut *conn, &mut cand, "edition", *observation_id, document_id).await?;
            } else if let Some((_, _, observation_id)) = stored {
                cand.checks.push(match_check(
                    "edition",
                    "duplicate",
                    "the original report has a stored result for this row, but its dates need review",
                    *observation_id,
                ));
            } else {
                bump(&mut summary, "copy_row_unmatched");
                cand.checks.push(Check {
                    name: "edition".into(),
                    ok: false,
                    detail: Some(ownhealth_normalize::COPY_ROW_UNMATCHED.into()),
                    reason: Some("duplicate".into()),
                });
            }
        }
        if let Some(prior) = old_rows.get(&cand.observation.alias_group) {
            // Ordinary results decide alone what becomes of the row: its card shows to people who may
            // not read the sensitive ones. Those only add a check that names them.
            let (sensitive, ordinary): (Vec<&OldObs>, Vec<&OldObs>) = prior.iter().partition(|old| old.sensitive);
            let (deciding, others) = if ordinary.is_empty() {
                (sensitive, Vec::new())
            } else {
                (ordinary, sensitive)
            };
            let (exact, unique_exact) = equal_results(&deciding, &cand.observation);
            // the same sample printed again: the row is the one stored result it equals, of either kind
            let reprinted = match exact {
                Some(_) => unique_exact,
                None => equal_results(&others, &cand.observation).1,
            };
            if trusted_for_edition
                && dates_ok
                && let Some(old) = reprinted
                && editions_of.of(old) == Some(EditionMatch::Sample)
            {
                if link_confirmed_row(&mut *conn, run_id, document_id, &cand, old.id).await? {
                    // once, also when the report prints the row twice
                    if old.status == "provisional" && !provisional && confirmed.insert(old.id) {
                        confirm_observation(&mut *conn, old.id).await?;
                    }
                    // A final row may also be the final form of a sensitive provisional result. Only who
                    // may read that one is asked: the item shows to nobody else.
                    let waiting = others.iter().filter(|other| {
                        !provisional
                            && other.id != old.id
                            && other.status == "provisional"
                            && same_edition_result(other, &cand.observation)
                    });
                    for other in waiting {
                        let item = amended_item(&mut *conn, run_id, &doc, &cand, other, provisional).await?;
                        keep_date_read_in(&mut *conn, Some(item), date_read_in).await?;
                        keep_amendment_matches(&mut *conn, item, &cand, &input, Vec::new()).await?;
                        summary.queued += 1;
                        bump(&mut summary, "amended_value");
                    }
                    summary.skipped += 1;
                    bump(&mut summary, "identical_in_earlier_edition");
                    continue;
                }
                // the stored row was replaced while this document was read, or a later report holds it: a person
                // decides, and the row is no amendment target
                hold_beside(&mut *conn, &mut cand, "edition", old.id, document_id).await?;
            } else {
                // Without an equivalent reading, only a single prior result can be
                // designated as the target of an amendment.
                let target = unique_exact.or(match deciding.as_slice() {
                    [old] => Some(*old),
                    _ => None,
                });
                if let Some(old) = target
                    && editions_of.of(old) != Some(EditionMatch::DifferentSample)
                    && (exact.is_none() || old.status == "provisional")
                {
                    let item = amended_item(&mut *conn, run_id, &doc, &cand, old, provisional).await?;
                    keep_date_read_in(&mut *conn, Some(item), date_read_in).await?;
                    let told = others.iter().map(|old| edition_check(old, &cand.observation)).collect();
                    keep_amendment_matches(&mut *conn, item, &cand, &input, told).await?;
                    summary.queued += 1;
                    bump(&mut summary, "amended_value");
                    continue;
                }
                cand.checks.extend(
                    exact
                        .or(deciding.first().copied())
                        .map(|old| edition_check(old, &cand.observation)),
                );
                editions.extend(prior.iter().map(|old| edition_check(old, &cand.observation)));
            }
        }
        // dedup level 3: the same fact (analyte, specimen time, value, lab) already stored is linked,
        // not stored twice; a maybe-same fact goes to a person. Only a row that passes every check on a
        // document of this person is cited as one more source; any other waits with the rest. The
        // normalizer's own `duplicate` flag is this very match, so it does not count against it.
        let clean = identity == "matched"
            && cand.row_conf >= threshold
            && cand.checks.iter().filter(|c| c.name != "duplicate").all(|c| c.ok);
        match match_observation(&mut *conn, &cand.observation, provider.as_deref(), time_known).await? {
            ObservationMatch::Same { observation_id } if !clean => {
                cand.checks
                    .push(match_check("duplicate", "duplicate", ALREADY_STORED, observation_id))
            }
            ObservationMatch::Same { observation_id } => {
                if let Some(sample_hash) = sample_hash.as_deref()
                    && has_different_sample(&mut *conn, observation_id, sample_hash).await?
                {
                    cand.checks
                        .push(match_check("duplicate", "duplicate", OTHER_SAMPLE, observation_id));
                } else if link_confirmed_row(&mut *conn, run_id, document_id, &cand, observation_id).await? {
                    summary.skipped += 1;
                    bump(&mut summary, "duplicate");
                    continue;
                } else {
                    // the stored row was replaced while this document was read: its successor may hold
                    // another value, or a later report holds it. So a person decides
                    hold_beside(&mut *conn, &mut cand, "duplicate", observation_id, document_id).await?;
                }
            }
            ObservationMatch::Review { observation_id, reason } => {
                cand.checks
                    .push(match_check("duplicate", &reason, MAYBE_SAME, observation_id));
            }
            ObservationMatch::New => {}
        }
        // a different value for the same analyte and day, already stored: a person decides
        let day = day_results(&mut *conn, &cand.observation, document_id).await?;
        cand.checks.extend(latest_conflict(&day, &cand.observation));
        let result = submit_candidate(&mut *conn, run_id, &cand, allowance, identity, threshold, provisional).await?;
        if result.state == "auto_accepted" {
            summary.accepted += 1;
        } else {
            keep_date_read_in(&mut *conn, result.review_item_id, date_read_in).await?;
            let facts = match_observations(&mut *conn, &cand.observation, provider.as_deref(), time_known).await?;
            let same = same_fact_checks(&mut *conn, facts, sample_hash.as_deref()).await?;
            let others = normalizer_matches(&mut *conn, &input).await?;
            let matches = stored_matches(same, &day, &cand.observation, others, editions, &cand.checks);
            keep_matches(&mut *conn, result.review_item_id, &matches).await?;
            summary.queued += 1;
            for r in &result.reasons {
                bump(&mut summary, r);
            }
        }
    }

    let pending: Vec<_> = ext.rows_with_locale("pending").collect();
    let trusted_pending = pending
        .iter()
        .all(|(table, row, _)| row.conf(table.spec.prior) >= threshold && !ext.no_table_pages.contains(&row.page_no));
    sqlx::query("delete from expected_test where report_document_id = $1")
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    if !uncertain_visibility && trusted_pending {
        for (_, row, locale) in pending {
            let group = alias_group(&mut *conn, row, locale).await?;
            sqlx::query(
                "insert into expected_test (report_document_id, printed_name, alias_group, reason) values ($1, $2, $3, $4)",
            )
            .bind(document_id)
            .bind(row.text("name"))
            .bind(group)
            .bind(row.text("value"))
            .execute(&mut *conn)
            .await?;
        }
    } else {
        // The expected-test list belongs to the entire report, even during a partial OCR pass.
        let pages: BTreeSet<_> = pending.iter().map(|(_, row, _)| row.page_no).collect();
        if !pages.is_empty() {
            pending_document(&mut *conn, &doc, &pages.into_iter().collect::<Vec<_>>(), "no_table").await?;
            if !summary.reasons.contains_key("pending_document") {
                summary.queued += 1;
                summary.reasons.insert("pending_document".into(), 1);
            }
        }
    }
    finish_extraction_run(&mut *conn, run_id, "done", None).await?;
    Ok(summary)
}

fn bump(s: &mut ImportSummary, reason: &str) {
    *s.reasons.entry(reason.to_string()).or_default() += 1;
}

/// Dedup level 2: store each page's pHash (the simhash went in with the page) and look for an earlier
/// document of the profile with the same pages. A PDF that will not render has no pHash; its text
/// simhash still counts. A photo or scan stored as an image is hashed as its one page.
async fn near_duplicate(conn: &mut PgConnection, blobs: &BlobStore, doc: &Doc) -> Result<Option<NearDuplicate>> {
    let (blobs, sha) = (blobs.clone(), hex::encode(&doc.blob_sha256));
    let owner = BlobOwner::of_document(doc.profile_id, doc.id);
    let image = doc.mime.starts_with("image/");
    let hashes = tokio::task::spawn_blocking(move || -> Result<Vec<Option<u64>>> {
        let data = blobs.get_bytes(owner, &sha)?;
        if image {
            crate::pages::image_phash(&data)
        } else {
            page_phashes(&data)
        }
    })
    .await
    .map_err(|e| Error::Other(anyhow::anyhow!("page fingerprint task failed: {e}")))?
    .unwrap_or_else(|e| {
        tracing::warn!(document_id = %doc.id, error = %e, "page fingerprints skipped");
        Vec::new()
    });
    for (page_no, h) in (1..).zip(hashes) {
        if h.is_some() {
            store_page_fingerprint(&mut *conn, doc.id, page_no, h, None).await?;
        }
    }
    find_near_duplicate(conn, doc.id).await
}

async fn has_open_item(conn: &mut PgConnection, document_id: Uuid, kind: &str) -> Result<bool> {
    let found: Option<i32> =
        sqlx::query_scalar("select 1 from review_item where document_id = $1 and kind = $2 and status = 'open'")
            .bind(document_id)
            .bind(kind)
            .fetch_optional(conn)
            .await?;
    Ok(found.is_some())
}

/// Whether an import has read `document_id` to the end. What an agent read does not count.
async fn was_read(conn: &mut PgConnection, document_id: Uuid) -> Result<bool> {
    let done: Option<i32> = sqlx::query_scalar(
        "select 1 from extraction_run where document_id = $1 and status = 'done' and extractor <> 'agent'",
    )
    .bind(document_id)
    .fetch_optional(conn)
    .await?;
    Ok(done.is_some())
}

async fn flag_near(
    conn: &mut PgConnection,
    doc: &Doc,
    near: Option<&NearDuplicate>,
    summary: &mut ImportSummary,
) -> Result<()> {
    if let Some(n) = near {
        flag_near_duplicate(conn, doc.id, n).await?;
        summary.queued += 1;
        bump(summary, "near_duplicate");
    }
    Ok(())
}

/// PDF parsing is CPU work: off the async worker threads.
/// With `ocr` pages, they replace the PDF's pages of the same number (an image has no PDF pages).
async fn tokio_blocking_extract(data: Vec<u8>, pdf: bool, ocr: Option<Vec<PageModel>>) -> Result<Extraction> {
    let work = move || {
        let Some(pages) = ocr else { return extract(&data) };
        let mut model = if pdf {
            read_pdf(&data)?
        } else {
            PdfModel {
                pages: Vec::new(),
                metadata: Vec::new(),
                annotations: Vec::new(),
                flags: Map::new(),
            }
        };
        for page in pages {
            model.pages.retain(|p| p.page_no != page.page_no);
            model.pages.push(page);
        }
        model.pages.sort_by_key(|p| p.page_no);
        extract_model(model)
    };
    match tokio::task::spawn_blocking(work).await {
        Ok(r) => r,
        Err(e) => Err(Error::Other(anyhow::anyhow!("PDF extraction panicked: {e}"))),
    }
}

// ------------------------------------------------------------------- pages ----

/// Every page; with `ocr`, only the pages it read (`word_layer = 'ocr'`, `text_layer_ok` false). A page
/// read again with other words lets its old word layer go: once no page of the profile names it, its
/// removal is queued in this transaction, and the job keeps a file that any row still names. The document
/// row is locked, so the layers read here are the ones replaced.
async fn store_pages(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    profile: &Profile,
    document_id: Uuid,
    ext: &Extraction,
    ocr: Option<&OcrPages>,
) -> Result<()> {
    let owner = BlobOwner::Profile(profile.id);
    let stored = ext.trusted_cls.as_ref().unwrap_or(&ext.cls);
    let cfg = fts_config(stored.language.as_deref());
    let mut layers = Vec::new();
    for page in &ext.pdf.pages {
        let is_ocr = ocr.is_some_and(|o| o.pages.iter().any(|p| p.page_no == page.page_no));
        if ocr.is_some() && !is_ocr {
            continue;
        }
        let (engine, layer_kind) = match ocr.filter(|_| is_ocr) {
            Some(o) => (format!("{} {}", o.engine, o.engine_version), "ocr"),
            None => (
                format!("{ENGINE} {ENGINE_VERSION}"),
                if page.text_layer_ok { "text_layer" } else { "none" },
            ),
        };
        let layer = json!({
            "engine": engine,
            "width": page.width,
            "height": page.height,
            "words": page.words.iter().map(|w| w.as_dict()).collect::<Vec<_>>(),
        });
        layers.push((page, is_ocr, layer_kind, serde_json::to_vec(&layer)?));
    }
    // The word layers land under their write claims. This import holds the document row, so the claims
    // are tried, never waited for: a removal of the same bytes that holds or waits for its claim makes
    // the import fail and run again.
    let shas: Vec<String> = layers
        .iter()
        .map(|(.., bytes)| ownhealth_core::blobs::sha256_of(bytes))
        .collect();
    let Some(claim) = ownhealth_core::blobs::try_claim_writes(&mut *conn, owner, &shas).await? else {
        return Err(Error::Lifecycle(
            "a removal of the same bytes holds a word layer's claim; the import runs again".into(),
        ));
    };
    let page_nos: Vec<i32> = layers.iter().map(|(page, ..)| page.page_no).collect();
    let before: Vec<String> = sqlx::query_scalar(
        "select encode(words_blob, 'hex') from document_page \
         where document_id = $1 and page_no = any($2) and words_blob is not null",
    )
    .bind(document_id)
    .bind(&page_nos)
    .fetch_all(&mut *conn)
    .await?;
    for (page, is_ocr, layer_kind, bytes) in layers {
        let words_sha = blobs.write_bytes(&claim, owner, &bytes)?;
        sqlx::query(
            "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, words_blob, \
             flags, text_content, fts, word_layer, text_simhash) values ($1, $2, $3, $4, $5, $6, $7, $8, \
             to_tsvector(cast($9 as regconfig), $10), $11, $12) \
             on conflict (document_id, page_no) do update set width_pt = excluded.width_pt, \
             height_pt = excluded.height_pt, text_layer_ok = excluded.text_layer_ok, \
             words_blob = excluded.words_blob, flags = excluded.flags, text_content = excluded.text_content, \
             fts = excluded.fts, word_layer = excluded.word_layer, text_simhash = excluded.text_simhash",
        )
        .bind(document_id)
        .bind(page.page_no)
        .bind(page.width as f32)
        .bind(page.height as f32)
        .bind(page.text_layer_ok && !is_ocr)
        .bind(sha256_hex_to_bytes(&words_sha)?)
        .bind(Value::Object(page.flags.clone()))
        .bind(page.text(false))
        .bind(cfg)
        .bind(page.text(true))
        .bind(layer_kind)
        // dedup level 2: the simhash of the visible text (a scan has none until OCR)
        .bind(
            simhash64(&page.text(true))
                .filter(|_| page.text_layer_ok)
                .map(|h| h as i64),
        )
        .execute(&mut *conn)
        .await?;
    }
    let replaced: Vec<String> = before.into_iter().filter(|sha| !shas.contains(sha)).collect();
    if replaced.is_empty() {
        return Ok(());
    }
    // Scans with pages of one size share one layer without words. Only the reading that takes the last
    // page of this profile off a layer queues its removal: a removal per scan would hold the layer's
    // claim again and again, and each new scan would fail on it above. Two last readings that run at the
    // same moment each still see the other's page, and then the file stays.
    let unnamed: Vec<String> = sqlx::query_scalar(
        "select r.sha from unnest($1::text[]) as r(sha) where not exists (select 1 from document_page p \
         join document d on d.id = p.document_id where d.profile_id = $2 and p.words_blob = decode(r.sha, 'hex'))",
    )
    .bind(&replaced)
    .bind(profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let removals = unnamed.into_iter().map(|sha| (profile.id, sha));
    ownhealth_core::blobs::queue_removals(&mut *conn, profile.household_id, removals).await?;
    Ok(())
}

/// Python `datetime.isoformat()` of a naive datetime.
fn naive_iso(d: &NaiveDateTime) -> String {
    let s = d.format("%Y-%m-%dT%H:%M:%S").to_string();
    match d.and_utc().timestamp_subsec_micros() {
        0 => s,
        us => format!("{s}.{us:06}"),
    }
}

async fn update_document(
    conn: &mut PgConnection,
    doc: &Doc,
    ext: &Extraction,
    identity: &str,
    guess: Option<Uuid>,
    sample_hash: Option<&str>,
    date_order: Option<Value>,
) -> Result<()> {
    let c = ext.trusted_cls.as_ref().unwrap_or(&ext.cls);
    let mut flags: Map<String, Value> = ext.pdf.flags.clone();
    if !ext.pdf.metadata.is_empty() || !ext.pdf.annotations.is_empty() {
        let mut m: Map<String, Value> = ext.pdf.metadata.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        if !ext.pdf.annotations.is_empty() {
            m.insert("annotations".into(), json!(ext.pdf.annotations));
        }
        flags.insert("metadata_text".into(), Value::Object(m));
    }
    let profile_guess = match guess {
        Some(g) => Some(g.to_string()),
        None if identity == "matched" => doc.profile_id.map(|p| p.to_string()),
        None => None,
    };
    flags.insert(
        "guess".into(),
        json!({
            "doc_type": c.doc_type,
            "profile_id": profile_guess,
            "collected_at": c.collected_at.as_ref().map(naive_iso),
            "provider": ext.template.as_ref().map(|t| t.provider_name.clone()),
            "template_score": ext.template_score,
            "confirmed": false,
        }),
    );
    if sample_hash.is_some() || ext.pdf.has_uncertain_visibility() {
        flags.insert("sample_hash".into(), json!(sample_hash));
    }
    if let Some(date_order) = date_order {
        flags.insert(crate::date_order::FLAG.into(), date_order);
    }
    flags.insert(
        ownhealth_core::review::NUMBER_FORMATS.into(),
        Value::Object(ext.number_formats()),
    );
    // the stored time does not show whether a midnight was printed, nor whether a clock counts
    let (precision, _) = printed_timing(c);
    let alone = |at: NaiveDateTime| ownhealth_core::review::collected_precision(at.time(), None);
    if c.collected_at.is_some_and(|at| alone(at) != Some(precision)) {
        flags.insert(
            ownhealth_core::review::COLLECTED_PRECISION.into(),
            json!(precision.as_str()),
        );
    }
    let name_hash = c.patient_name.as_deref().map(|n| {
        let toks: Vec<String> = name_tokens(n).into_iter().collect();
        Sha256::digest(toks.join(" ").as_bytes()).to_vec()
    });
    sqlx::query(
        "update document set pages = $1, doc_type = coalesce(doc_type, $2), language = $3, \
         provider_name = coalesce(provider_name, $4), provider_fingerprint = $5, report_status = $6, \
         collected_at = case when flags->'dates' ? 'chosen' then collected_at else $7 end, reported_at = $8, \
         identity_name_hash = $9, identity_birth_date = $10, \
         identity_match = $11, flags = (flags - $14::text) || $12 where id = $13",
    )
    .bind(ext.pdf.pages.len() as i32)
    .bind(&c.doc_type)
    .bind(&c.language)
    .bind(ext.template.as_ref().map(|t| t.provider_name.clone()))
    .bind(ext.template.as_ref().map(|t| t.id.clone()))
    .bind((c.doc_type == "lab_report").then(|| c.report_status.clone()))
    .bind(c.collected_at.map(|d| d.and_utc()))
    .bind(c.reported_at.map(|d| d.and_utc()))
    .bind(name_hash)
    .bind(c.birth_date)
    .bind(identity)
    .bind(Value::Object(flags))
    .bind(doc.id)
    .bind(ownhealth_core::review::COLLECTED_PRECISION)
    .execute(conn)
    .await?;
    Ok(())
}

fn guess_profile(
    members: &[(Uuid, String, Option<chrono::NaiveDate>)],
    page_lines: &[String],
    ext: &Extraction,
) -> Option<Uuid> {
    let mut matched = Vec::new();
    for (id, name, birth) in members {
        let others: Vec<HouseholdMember<'_>> = members
            .iter()
            .filter(|(other_id, _, _)| other_id != id)
            .map(|(_, n, b)| HouseholdMember {
                display_name: n,
                birth_date: *b,
            })
            .collect();
        if identity_match_in_household(
            page_lines,
            ext.cls.patient_name.as_deref(),
            ext.cls.birth_date,
            name,
            *birth,
            &others,
        ) == "matched"
        {
            matched.push(*id);
        }
    }
    if matched.len() == 1 {
        matched.first().copied()
    } else {
        None
    }
}

// ------------------------------------------------------------- review items ----

/// One review item: this document waits for an outside agent (MCP propose) or manual entry.
async fn pending_document(conn: &mut PgConnection, doc: &Doc, pages: &[i32], why: &str) -> Result<Uuid> {
    add_pending_pages(conn, doc.id, doc.household_id, doc.profile_id, pages, why).await
}

/// File `pages` of a document as waiting for a person or an agent, with `why`. A document has one
/// open `pending_document` item: pages added while it is open join it (`pages` is the union, and
/// `page_why` keeps each page's own reason once two reasons meet), so no page is left out of it.
pub async fn add_pending_pages(
    conn: &mut PgConnection,
    document_id: Uuid,
    household_id: Uuid,
    profile_id: Option<Uuid>,
    pages: &[i32],
    why: &str,
) -> Result<Uuid> {
    let existing: Option<(Uuid, Value)> = sqlx::query_as(
        "select id, payload from review_item where document_id = $1 and kind = 'pending_document' and status = 'open' \
         for update",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, mut payload)) = existing {
        let old_why = payload.get("why").and_then(Value::as_str).unwrap_or(why).to_string();
        let old: BTreeSet<i32> = payload
            .get("pages")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_i64().and_then(|n| i32::try_from(n).ok()))
                    .collect()
            })
            .unwrap_or_default();
        let new: Vec<i32> = pages.iter().copied().filter(|p| !old.contains(p)).collect();
        if new.is_empty() {
            return Ok(id);
        }
        let mut page_why: Map<String, Value> = match payload.get("page_why") {
            Some(Value::Object(m)) => m.clone(),
            _ => old.iter().map(|p| (p.to_string(), json!(old_why))).collect(),
        };
        for p in &new {
            page_why.insert(p.to_string(), json!(why));
        }
        let all: BTreeSet<i32> = old.into_iter().chain(new).collect();
        if let Value::Object(m) = &mut payload {
            m.insert("pages".into(), json!(all));
            if page_why.values().any(|w| w.as_str() != Some(old_why.as_str())) {
                m.insert("page_why".into(), Value::Object(page_why));
            }
        }
        sqlx::query("update review_item set payload = $2 where id = $1")
            .bind(id)
            .bind(&payload)
            .execute(&mut *conn)
            .await?;
        return Ok(id);
    }
    create_item(
        conn,
        &ReviewItemIn {
            kind: "pending_document".into(),
            household_id: Some(household_id),
            profile_id,
            payload: json!({"document_id": document_id.to_string(), "pages": pages, "why": why}),
            document_id: Some(document_id),
            ref_table: Some("document".into()),
            ref_id: Some(document_id),
            ..ReviewItemIn::default()
        },
    )
    .await
}

async fn identity_item(conn: &mut PgConnection, doc: &Doc, guess: Uuid) -> Result<Uuid> {
    create_item(
        conn,
        &ReviewItemIn {
            kind: "document_identity".into(),
            household_id: Some(doc.household_id),
            profile_id: doc.profile_id,
            payload: json!({
                "document_id": doc.id.to_string(),
                "uploaded_to": doc.profile_id.map(|p| p.to_string()),
                "suggested_profile_id": guess.to_string(),
            }),
            reasons: vec!["identity_mismatch".into()],
            document_id: Some(doc.id),
            ref_table: Some("profile".into()),
            ref_id: Some(guess),
            ..ReviewItemIn::default()
        },
    )
    .await
}

/// A candidate row stored as it is, linked (`confirmed`) or waiting (`in_review`).
async fn insert_candidate(
    conn: &mut PgConnection,
    run_id: Uuid,
    cand: &CandidateIn,
    state: &str,
    obs_id: Option<Uuid>,
) -> Result<Uuid> {
    let bbox: Vec<f32> = cand.bbox.iter().map(|v| *v as f32).collect();
    Ok(sqlx::query_scalar(
        "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf, reasons, state, \
         observation_id) values ($1, $2, $3, $4, $5, $6, $7, $8) returning id",
    )
    .bind(run_id)
    .bind(cand.page_no)
    .bind(&bbox)
    .bind(&cand.cells)
    .bind(cand.row_conf as f32)
    .bind(failed_reasons(&cand.checks))
    .bind(state)
    .bind(obs_id)
    .fetch_one(conn)
    .await?)
}

/// Makes the row wait for a person when [`link_confirmed_row`] did not cite the stored result that it equals. The failed
/// check `name` names that result, and the row gets its labels: its card shows the same value.
async fn hold_beside(
    conn: &mut PgConnection,
    cand: &mut CandidateIn,
    name: &str,
    observation_id: Uuid,
    document_id: Uuid,
) -> Result<()> {
    let labels: Option<Vec<String>> =
        sqlx::query_scalar("select sensitivity from observation where id = $1 and profile_id = $2")
            .bind(observation_id)
            .bind(cand.observation.profile_id)
            .fetch_optional(&mut *conn)
            .await?;
    keep_labels(&mut cand.observation, labels.unwrap_or_default());
    let detail = if is_of_later_report(conn, observation_id, document_id).await? {
        ALREADY_STORED
    } else {
        "the stored result changed while this document was read"
    };
    cand.checks.push(match_check(name, "duplicate", detail, observation_id));
    Ok(())
}

pub(crate) const MAYBE_SAME: &str = "maybe the same result as one already stored";
pub(crate) const ALREADY_STORED: &str = "the same result is already stored";
const OTHER_SAMPLE: &str = "the same reading is stored for a different printed sample ID";

/// A failed check that tells of a stored result. It names the result, so the review card can leave it out for
/// a reviewer who may not read that one ([`ownhealth_normalize::matched_observation`], issue 551).
pub(crate) fn match_check(name: &str, reason: &str, detail: &str, observation_id: Uuid) -> Check {
    Check {
        name: name.into(),
        ok: false,
        detail: Some(format!("{detail} ({observation_id})")),
        reason: Some(reason.into()),
    }
}

fn conflict_check(old: &OldObs) -> Check {
    let value = old.printed_value.as_deref().unwrap_or("None");
    match_check(
        "conflict",
        "conflict",
        &format!("another document holds {value} for this date"),
        old.id,
    )
}

/// The conflict with the latest of the results other documents hold for the day ([`day_results`]).
pub(crate) fn latest_conflict(day: &[OldObs], obs: &ObservationIn) -> Option<Check> {
    day.first().filter(|old| !same_value(old, obs)).map(conflict_check)
}

/// Keeps the checks of [`stored_matches`] on the review item of a held row.
async fn keep_matches(conn: &mut PgConnection, item: Option<Uuid>, matches: &[Check]) -> Result<()> {
    if matches.is_empty() {
        return Ok(());
    }
    sqlx::query("update review_item set payload = payload || jsonb_build_object($2::text, $3::jsonb) where id = $1")
        .bind(item)
        .bind(STORED_MATCHES)
        .bind(serde_json::to_value(matches)?)
        .execute(conn)
        .await?;
    Ok(())
}

/// Keeps the matches of an amendment: like an archive row, it is compared only by the normalizer. `told`
/// are the checks of sensitive results the earlier edition holds beside the one it amends.
async fn keep_amendment_matches(
    conn: &mut PgConnection,
    item: Uuid,
    cand: &CandidateIn,
    input: &RowIn<'_>,
    told: Vec<Check>,
) -> Result<()> {
    let compared = normalizer_matches(&mut *conn, input).await?;
    let matches = stored_matches(Vec::new(), &[], &cand.observation, compared, told, &cand.checks);
    keep_matches(conn, Some(item), &matches).await
}

/// The first of `results` that equals the row, and the one that does when no other equals it too.
fn equal_results<'a>(results: &[&'a OldObs], obs: &ObservationIn) -> (Option<&'a OldObs>, Option<&'a OldObs>) {
    let mut equal = results.iter().copied().filter(|old| same_edition_result(old, obs));
    let first = equal.next();
    (first, first.filter(|_| equal.next().is_none()))
}

/// Keeps on the review item of a held row how its printed date was read ([`DATE_READ_IN`]).
async fn keep_date_read_in(conn: &mut PgConnection, item: Option<Uuid>, read_in: Option<&str>) -> Result<()> {
    let (Some(item), Some(read_in)) = (item, read_in) else {
        return Ok(());
    };
    sqlx::query("update review_item set payload = payload || jsonb_build_object($2::text, $3::text) where id = $1")
        .bind(item)
        .bind(DATE_READ_IN)
        .bind(read_in)
        .execute(conn)
        .await?;
    Ok(())
}

/// What an earlier edition's result says of a row of the same analyte.
fn edition_check(old: &OldObs, obs: &ObservationIn) -> Check {
    let (reason, detail) = if same_edition_result(old, obs) {
        ("duplicate", "the earlier edition holds the same result")
    } else {
        ("conflict", "the earlier edition holds another result")
    };
    match_check("edition", reason, detail, old.id)
}

/// The checks for every stored fact that is, or may be, the row's own.
pub(crate) async fn same_fact_checks(
    conn: &mut PgConnection,
    facts: Vec<ObservationMatch>,
    sample_hash: Option<&str>,
) -> Result<Vec<Check>> {
    let mut checks = Vec::with_capacity(facts.len());
    for fact in facts {
        let (id, reason, detail) = match fact {
            ObservationMatch::New => continue,
            ObservationMatch::Review { observation_id, reason } => (observation_id, reason, MAYBE_SAME),
            ObservationMatch::Same { observation_id } => {
                let other_sample = match sample_hash {
                    Some(hash) => has_different_sample(&mut *conn, observation_id, hash).await?,
                    None => false,
                };
                let detail = if other_sample { OTHER_SAMPLE } else { ALREADY_STORED };
                (observation_id, "duplicate".to_string(), detail)
            }
        };
        checks.push(match_check("duplicate", &reason, detail, id));
    }
    Ok(checks)
}

/// One check of each kind for each stored result a held row matches (`STORED_MATCHES`): the facts that may be its own (`same`),
/// the other values of its `day`, the results the normalizer compared it with (`others`), any other its `own`
/// checks name, and what an earlier edition holds. Each is worded from the row and that result alone, and
/// the order never depends on which others there are, so the ones a reviewer may read are what the card
/// would show with no other result on file.
pub(crate) fn stored_matches(
    same: Vec<Check>,
    day: &[OldObs],
    obs: &ObservationIn,
    others: Vec<Check>,
    editions: Vec<Check>,
    own: &[Check],
) -> Vec<Check> {
    let (own_editions, own): (Vec<Check>, Vec<Check>) = own.iter().cloned().partition(|check| check.name == "edition");
    let day = day.iter().filter(|old| !same_value(old, obs)).map(conflict_check);
    let once = |checks: Vec<Check>| {
        let mut told = BTreeSet::new();
        checks.into_iter().filter(move |check| {
            ownhealth_normalize::matched_result(&check.name, check.detail.as_deref())
                .is_some_and(|id| told.insert((id, check.name.clone())))
        })
    };
    let results = same.into_iter().chain(day).chain(others).chain(own).collect();
    let editions = editions.into_iter().chain(own_editions).collect();
    once(results).chain(once(editions)).collect()
}

/// Cites this document's row as one more source of a stored observation, when that observation is
/// still live: it is locked first, so nothing is written for a row superseded meanwhile (false), and a
/// supersession after this point carries the citation to its successor. Nor is anything written for a result of a later
/// report ([`is_of_later_report`]).
async fn link_confirmed_row(
    conn: &mut PgConnection,
    run_id: Uuid,
    document_id: Uuid,
    cand: &CandidateIn,
    observation_id: Uuid,
) -> Result<bool> {
    if is_of_later_report(&mut *conn, observation_id, document_id).await?
        || !lock_live_observation(&mut *conn, observation_id).await?
    {
        return Ok(false);
    }
    let row_id = insert_candidate(conn, run_id, cand, "confirmed", Some(observation_id)).await?;
    let src = SrcIn {
        profile_id: Some(cand.observation.profile_id),
        document_id: Some(document_id),
        page_no: Some(cand.page_no),
        bbox: Some(cand.bbox),
        label: Some(region_label(conn, document_id, cand.page_no, Some(&cand.observation.effective_at)).await?),
        extraction_run_id: Some(run_id),
        candidate_row_id: Some(row_id),
        ..SrcIn::new("document_region")
    };
    let src_id = create_src(conn, &src).await?;
    link_observation(conn, observation_id, &src_id, Some(document_id)).await?;
    Ok(true)
}

/// The kind of a row that would replace a result of an earlier edition, and the reason it waits.
pub(crate) const AMENDED_KIND: &str = "amended_report";
pub(crate) const AMENDED_REASON: &str = "amended_value";

async fn amended_item(
    conn: &mut PgConnection,
    run_id: Uuid,
    doc: &Doc,
    cand: &CandidateIn,
    old: &OldObs,
    provisional: bool,
) -> Result<Uuid> {
    let row_id = insert_candidate(&mut *conn, run_id, cand, "in_review", None).await?;
    let obs = ObservationIn {
        candidate_row_id: Some(row_id),
        ..cand.observation.clone()
    };
    let src = SrcIn {
        profile_id: Some(obs.profile_id),
        document_id: Some(doc.id),
        page_no: Some(cand.page_no),
        bbox: Some(cand.bbox),
        label: Some(region_label(&mut *conn, doc.id, cand.page_no, Some(&obs.effective_at)).await?),
        extraction_run_id: Some(run_id),
        candidate_row_id: Some(row_id),
        ..SrcIn::new("document_region")
    }
    .validate()?;
    let mut reasons: BTreeSet<String> = failed_reasons(&cand.checks).into_iter().collect();
    reasons.insert(AMENDED_REASON.into());
    let mut payload = json!({
        "observation": serde_json::to_value(&obs)?,
        "src": serde_json::to_value(&src)?,
        "checks": serde_json::to_value(&cand.checks)?,
        "cells": cand.cells,
        "page_no": cand.page_no,
        "bbox": cand.bbox,
        "old_observation_id": old.id.to_string(),
        "old_printed_value": old.printed_value,
        "old_document_id": old.document_id.map(|d| d.to_string()),
        "provisional": provisional,
    });
    if let Value::Object(m) = &mut payload {
        put_precision(m, cand.effective_precision);
    }
    create_item(
        conn,
        &ReviewItemIn {
            kind: AMENDED_KIND.into(),
            household_id: Some(doc.household_id),
            profile_id: doc.profile_id,
            payload,
            reasons: reasons.into_iter().collect(),
            document_id: Some(doc.id),
            candidate_row_id: Some(row_id),
            observation_id: Some(old.id),
            row_conf: Some(cand.row_conf),
            ..ReviewItemIn::default()
        },
    )
    .await
}

fn merge(base: &Value, over: Option<&Value>) -> Value {
    let mut m = base.as_object().cloned().unwrap_or_default();
    if let Some(Value::Object(o)) = over {
        for (k, v) in o {
            m.insert(k.clone(), v.clone());
        }
    }
    Value::Object(m)
}

/// The code of the refusal to replace a result that reads another way by now, or that a person corrected.
pub const EARLIER_RESULT_CHANGED: &str = "earlier_result_changed";

/// Its message. A person can have corrected the result, and replacing that version would drop the correction.
pub const EARLIER_RESULT_CHANGED_MESSAGE: &str = "The saved result has changed since this card was made, so nothing \
     was stored. Look at the saved result first. If the value on this card is right, reject the card and correct the \
     saved result by hand.";

/// The refusal of an accept on another day than the one of the result it replaces.
pub const AMENDED_ANOTHER_DAY: &str = "This value has another day than the earlier result it would replace. To \
     replace that result, accept the value with the day of that result. To keep both, reject the value and enter it \
     by hand.";

/// The same while the date order of the document can still be chosen, which moves the row to its own day.
pub const AMENDED_CHOOSE_ORDER: &str = "Choose the date order of the document first. This value has another day than \
     the earlier result it would replace.";

/// An amended value replaces a result of its own day, so each of `days` has to be that day (#647): on another
/// one the earlier result would leave the record, and it was not the same test. All are calendar days where the
/// sample was taken, as a stored result shows its own.
async fn refuse_another_day(conn: &mut PgConnection, item: &ReviewItem, old: Uuid, days: &[NaiveDate]) -> Result<()> {
    let old_day = ownhealth_core::review::stored_day(&mut *conn, old).await?;
    if old_day.is_none_or(|old_day| days.iter().all(|day| *day == old_day)) {
        return Ok(()); // a missing result is refused by the write itself
    }
    let unanswered: Option<bool> = sqlx::query_scalar(
        "select coalesce((flags #>> '{date_order,unclear}')::boolean, false) \
           and flags #>> '{date_order,chosen}' is null from document where id = $1",
    )
    .bind(item.document_id)
    .fetch_optional(conn)
    .await?;
    let message = if unanswered == Some(true) {
        AMENDED_CHOOSE_ORDER
    } else {
        AMENDED_ANOTHER_DAY
    };
    Err(Error::Review(message.into()))
}

/// Accepting an amended value supersedes the earlier edition's observation. When that one was only derived again since
/// the import, and reads the same, its newest version is replaced (#651). Any other newer version is replaced only when
/// the route says that the reviewer knows it (`ownhealth_core::review::SEEN_VERSION`).
pub(crate) async fn accept_amended(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let p = &item.payload;
    // a reviewer changes only the columns `ObservationEdit` lists, then the row is judged again on
    // the date and value it is stored with, as every correction and rederive judge it
    let edit = ownhealth_core::observations::ObservationEdit::from_json(edits)?;
    let obs = ObservationIn::from_json(p["observation"].clone())?;
    let precision = payload_precision(p)?;
    let (obs, edit) = ownhealth_core::review::shown_for_edit(&mut *conn, p, obs, edit).await?;
    let (obs, _, reread) = edit.apply(obs, precision)?;
    let timing = ownhealth_core::observations::EffectiveTiming::new(obs.effective_at, precision);
    let obs = ownhealth_core::observations::judged(&mut *conn, obs, timing, None, &reread).await?;
    let src_v = merge(
        &p["src"],
        Some(&json!({"actor_kind": "user", "actor_id": user_id.to_string()})),
    );
    let src: SrcIn = serde_json::from_value::<SrcIn>(src_v)
        .map_err(|e| Error::Invalid(e.to_string()))?
        .validate()?;
    let named_id = p["old_observation_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| Error::Review("amended_report item without old_observation_id".into()))?;
    let old_id = ownhealth_core::review_locks::hold_newest_version(&mut *conn, named_id).await?;
    let old = get_observation(&mut *conn, old_id).await?;
    if old.as_ref().is_some_and(|old| old.status == "retracted") {
        return Err(Error::Review(
            "The result this row would replace was withdrawn, so the row cannot be accepted.".into(),
        ));
    }
    // the reviewer's card showed this version, a correction too, or it shows them the same as the one the item names
    let shown = p[ownhealth_core::review::SEEN_VERSION].as_str() == Some(old_id.to_string().as_str());
    if old_id != named_id && !shown {
        let named = get_observation(&mut *conn, named_id).await?;
        let same = named
            .zip(old)
            .is_some_and(|(named, old)| only_derived_again(&named, &old));
        if !same {
            return Err(Error::coded(
                EARLIER_RESULT_CHANGED,
                EARLIER_RESULT_CHANGED_MESSAGE,
                json!({}),
                true,
            ));
        }
    }
    // the day the value is stored on, and the one the accept names: at an equal instant they can differ
    let named = match precision {
        EffectivePrecision::Date => ownhealth_core::review::named_day(edits),
        EffectivePrecision::Exact | EffectivePrecision::Unspecified => None,
    };
    let days: Vec<NaiveDate> = std::iter::once(timing.calendar_date()).chain(named).collect();
    refuse_another_day(&mut *conn, item, old_id, &days).await?;
    let status = if p["provisional"].as_bool() == Some(true) {
        "provisional"
    } else {
        "current"
    };
    let committed = supersede_observation_with_options(
        &mut *conn,
        old_id,
        &obs,
        &SrcRef::New(src),
        "amended report",
        &CommitOptions {
            status,
            reviewed_by: Some(user_id),
            ..CommitOptions::new("person").with_timing(&timing)
        },
    )
    .await?;
    if let Some(row) = item.candidate_row_id {
        sqlx::query("update candidate_row set state = 'confirmed', observation_id = $1 where id = $2")
            .bind(committed.id)
            .bind(row)
            .execute(conn)
            .await?;
    }
    Ok(vec![committed.id])
}

pub use ownhealth_core::review::identity_destination;

/// Accepting the suggestion moves the document to the profile named on its pages and re-imports it.
pub(crate) async fn accept_identity(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    item: &ReviewItem,
    locked: Option<&DocumentState>,
    user_id: Uuid,
    edits: Option<&Value>,
    can_touch_cycle: bool,
) -> Result<Vec<Uuid>> {
    let target = identity_destination(item, edits)?
        .ok_or_else(|| Error::Invalid("document_identity item without a profile".into()))?;
    let document_id = item
        .document_id
        .ok_or_else(|| Error::Review("document_identity item without a document".into()))?;
    let locked = locked.ok_or_else(|| Error::Review("document_identity item without a document".into()))?;
    // an Apple Health export held for a birth date one day off: kept on its profile, the owner
    // confirms the two dates they were shown, and its import runs again
    if ownhealth_ingest_structured::apple_health::holds_birth_date(item) && Some(target) == item.profile_id {
        use ownhealth_ingest_structured::apple_health::{BirthDates, confirm_birth_date};
        confirm_birth_date(conn, item, user_id, BirthDates::seen(edits)?).await?;
        return Ok(Vec::new());
    }
    assign_locked_document(
        conn,
        blobs,
        locked,
        document_id,
        target,
        user_id,
        Some(item.id),
        can_touch_cycle,
    )
    .await?;
    Ok(Vec::new())
}

/// The job that reads a moved document again on its new profile (`documents::stored_job`); None for a file that no
/// import reads. Two mimes hold several kinds of file: a CSV is a CGM export only when its flags say so (`cgm`), else
/// an ECG that an Apple Health export brought, and JSON lines are a Garmin export's readings unless the file is a
/// clinical archive's (`archive`). A CGM export runs the CGM import of the stored document, which reads the file in
/// the zone it keeps.
fn reimport_kind(mime: &str, cgm: bool, archive: bool) -> Option<&'static str> {
    match mime {
        _ if cgm => Some("import.cgm_csv"),
        "text/csv" => None,
        ownhealth_core::archive::MIME if archive => None,
        _ => ownhealth_core::documents::stored_job(mime),
    }
}

/// Whether a current or provisional reading or record names the document as its source. Family history is left out: the
/// caller refuses for the relatives a file added, and the shared ones route again on the new profile. Cycle records
/// count only with `cycle`.
async fn has_live_records(conn: &mut PgConnection, document_id: Uuid, cycle: bool) -> Result<bool> {
    for table in ownhealth_core::lifecycle::LIFECYCLE_TABLES {
        if table == ownhealth_core::family::TABLE || (!cycle && matches!(table, "cycle_entry" | "cycle_interval")) {
            continue;
        }
        let direct = if table == "observation" {
            " or f.document_id = $1"
        } else {
            ""
        };
        let sql = format!(
            "select exists (select 1 from {table} f left join src s on s.id = f.src_id \
             where (s.document_id = $1{direct}) and f.status in ('current', 'provisional'))"
        );
        if sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(document_id)
            .fetch_one(&mut *conn)
            .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The refusal to move a file that something saved names, when no import brings that back. It never says what, how many
/// or of which kind: the person who moves the file may not be allowed to read it. It comes after the question for Cycle
/// access ([`withdraws_cycle_records`]), so nobody is told to remove a Cycle record that they cannot see.
const SAVED_FROM_FILE: &str = "a reading or record was saved from this file and would be lost, so it cannot move to another profile; remove that reading or record first";

/// Whether a current or provisional reading of the document came from an agent's proposal that a person accepted, also
/// when somebody corrected it since. The accepted proposal says so: a source can name the file and no row of an import
/// for other reasons (a structured import, a citation of an archive). The walk starts at what the accepted proposals of
/// the document saved, and goes forward to each later version. It stops at a version with a row of an import:
/// a value that an import put in the place of an agent's comes back with the import. A proposal can also hold readings
/// that cite no document, and those do not count. Only readings are asked for: a record that an agent proposes names no
/// document, and one that it corrects keeps the document of the record before it, which an import wrote.
async fn has_agent_readings(conn: &mut PgConnection, document_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "with recursive line (id) as ( \
           select unnest(i.result_ids) from review_item i where i.document_id = $1 and i.kind = 'agent_proposal' \
           union select next.id from line join observation next on next.supersedes = line.id \
             where next.candidate_row_id is null) \
         select exists (select 1 from line join observation o on o.id = line.id \
           where o.document_id = $1 and o.status in ('current', 'provisional'))",
    )
    .bind(document_id)
    .fetch_one(conn)
    .await?)
}

/// System/test-only helper: locks the document and moves it to `profile_id` with full Cycle
/// authority (`can_touch_cycle = true`). User-facing routes must lock first and call
/// [`assign_locked_document`] with the caller's `CYCLE_DATA` permission.
///
/// Confirm or change a document's profile. Open items of the old reading are dismissed, values
/// already committed from it are retracted, and the import runs again for the new profile (except
/// for a family-only SMART Health Card whose shared family observations are rerouted directly).
/// Everything the old reading brought in (observations, records, wearable samples) is withdrawn.
/// Returns the new import job id (None when the profile did not change, when a family-only SMART
/// Health Card moved with no re-import, or when no import reads the file). A refusal (another
/// household, the file already on that profile, a genome-facts file, a document that added local
/// relatives, a SMART Health Card that added records or has non-family items waiting for review, or a
/// file that no import reads and that a live reading or record names as its source, or a file with a
/// live reading that an agent proposed) is `Error::Review` (409).
/// The files move to the new profile's key in the same transaction, from the owner the locked row
/// holds, and the removal of the old copies is queued with it
/// (`ownhealth_core::documents::rekey_document`): every move path re-keys, and the re-import opens them.
pub async fn assign_document_as_system(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    document_id: Uuid,
    profile_id: Uuid,
    user_id: Uuid,
    skip_item: Option<Uuid>,
) -> Result<Option<i64>> {
    // In a transaction of its own: a savepoint under the caller's, a transaction under a bare
    // connection, so the locks hold until the move's writes are done.
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut tx, document_id, Some(profile_id)).await?;
    match assign_locked_document(
        &mut tx,
        blobs,
        &locked,
        document_id,
        profile_id,
        user_id,
        skip_item,
        true,
    )
    .await
    {
        Ok(moved) => {
            tx.commit().await?;
            Ok(moved)
        }
        Err(e) => {
            tx.rollback().await?;
            Err(e)
        }
    }
}

/// [`assign_document_as_system`] for a caller that already locked the move
/// (`review_locks::lock_document_for_change` or `try_lock_document_change` with `profile_id` as the
/// destination, or a review decision's move): `locked` is what it holds. The move takes no lock of a
/// lower step after them; a child that became active since is not in them and stays as it is.
#[allow(clippy::too_many_arguments)]
pub async fn assign_locked_document(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    locked: &DocumentState,
    document_id: Uuid,
    profile_id: Uuid,
    user_id: Uuid,
    skip_item: Option<Uuid>,
    can_touch_cycle: bool,
) -> Result<Option<i64>> {
    if !locked.is_move_of(document_id, Some(profile_id)) {
        return Err(Error::Other(anyhow::anyhow!(
            "the locks passed for moving document {document_id} are not that move's"
        )));
    }
    let doc = get_document(&mut *conn, document_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("document {document_id} not found")))?;
    let target: Option<Uuid> = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile_id)
        .fetch_optional(&mut *conn)
        .await?;
    if target != Some(doc.household_id) {
        return Err(Error::Review("the profile is not in this document's household".into()));
    }
    // A cycle CSV original stays with the rows it brought: they are on its profile and its sources
    // corroborate them there. The person retracts it and imports the file on the right profile.
    if doc.doc_type.as_deref() == Some(ownhealth_core::documents::CYCLE_DOC_TYPE) && doc.profile_id != Some(profile_id)
    {
        return Err(Error::coded(
            "cycle_wrong_profile",
            "A cycle file cannot move. In Cycle, correct any records it replaced, then retract the file \
             and import it on the right profile.",
            json!({}),
            true,
        ));
    }
    sqlx::query(
        "update document set flags = jsonb_set(flags, '{guess,confirmed}', 'true') where id = $1 and flags ? 'guess'",
    )
    .bind(document_id)
    .execute(&mut *conn)
    .await?;
    if doc.profile_id == Some(profile_id) {
        return Ok(None);
    }
    // The destination's blob lock, taken with the document's locks before the document row: an
    // approval of the same bytes holds it while it files them, so it either committed first and this
    // move sees its document, or waits for this move and finds the moved one.
    let family = ownhealth_core::documents::DocumentFamily::of_doc_type(doc.doc_type.as_deref());
    let clash = ownhealth_core::documents::find_by_blob(&mut *conn, None, Some(profile_id), &doc.blob_sha256, family)
        .await?
        .is_some_and(|d| d.id != document_id);
    if clash {
        return Err(Error::Review("that profile already holds this file".into()));
    }
    // A daily CSV's series stays on the profile it was imported for, with its original: moving the
    // file alone would leave the series readable from neither profile.
    let derived: bool = sqlx::query_scalar("select exists(select 1 from wearable_derivation where document_id = $1)")
        .bind(document_id)
        .fetch_one(&mut *conn)
        .await?;
    if derived {
        return Err(Error::Review(
            "this file holds a daily wearable series, so it cannot move to another profile".into(),
        ));
    }
    let (cgm, archive, is_shc, shc_only): (bool, bool, bool, bool) = sqlx::query_as(
        "select flags ? 'cgm_csv', flags ? 'archive_private', \
         (flags ? 'shc' or mime = $2 or exists (select 1 from document_source where document_id = $1 and channel = $3)), \
         coalesce((select bool_and(channel = $3) from document_source where document_id = $1), false) \
         from document where id = $1",
    )
    .bind(document_id)
    .bind(ownhealth_ingest_structured::shc::MIME)
    .bind(ownhealth_ingest_structured::shc::CHANNEL)
    .fetch_one(&mut *conn)
    .await?;
    let kind = reimport_kind(&doc.mime, cgm, archive);
    // whether an import of its own brings back what the file gave: not for a PDF, a photo, a card or a file that no
    // import reads
    let replayed = kind.is_some_and(|k| k != "import.pdf");
    // No job replays a card's bundle on the new profile (it re-runs as a PDF). Whatever the card
    // gave the family history would be retracted or dismissed with nothing to bring it back: the
    // relatives it added and a family candidate still open for review.
    if !replayed {
        // Relatives the card shared move with it (their observations route again on the new
        // profile, below); its own local relatives would be lost, as in v1.0.4.
        let relatives: bool = sqlx::query_scalar(
            "select exists (select 1 from family_member fm join src s on s.id = fm.src_id \
             where s.document_id = $1 and fm.ancestor_id is null and fm.status in ('current', 'provisional')) \
             or exists (select 1 from review_item where document_id = $1 and status = 'open' \
                        and payload->>'projection' = 'family_member' and id is distinct from $2)",
        )
        .bind(document_id)
        .bind(skip_item)
        .fetch_one(&mut *conn)
        .await?;
        if relatives {
            return Err(Error::Review(
                "this document added relatives to the family history, so it cannot move to another profile".into(),
            ));
        }
        if is_shc {
            // `import.pdf` does not replay a SMART Health Card's signed bundles, so moving one
            // would permanently retract any non-family clinical records and dismiss any non-family
            // open review items it supplied. Allow the move only when the card's sole contribution
            // is shared family data that `reroute_document_with` transfers below.
            let has_records = has_live_records(&mut *conn, document_id, true).await?;
            let has_non_family_open: bool = if has_records {
                false
            } else {
                // For mixed-channel documents (not SHC-only), `import.pdf` re-runs on the
                // destination and recreates ordinary image-review items (`pending_document` /
                // `job_failed`), so only non-replayable open items block the move.
                sqlx::query_scalar(
                    "select exists (select 1 from review_item where document_id = $1 and status = 'open' \
                     and id is distinct from $2 and kind not in ($3, $4, $5, $6) \
                     and ($7 or kind not in ('pending_document', 'job_failed')))",
                )
                .bind(document_id)
                .bind(skip_item)
                .bind(ownhealth_core::family::intake::LINK)
                .bind(ownhealth_core::family::intake::CHANGE)
                .bind(ownhealth_core::family::intake::CONFLICT)
                .bind(ownhealth_core::family::intake::ADOPT)
                .bind(shc_only)
                .fetch_one(&mut *conn)
                .await?
            };
            if has_records || has_non_family_open {
                return Err(Error::Review(
                    "this SMART Health Card added records or has items waiting for review that would be lost, so it cannot move to another profile; retract it and import it on the right profile".into(),
                ));
            }
        } else if kind.is_none()
            && (withdraws_cycle_records(&mut *conn, document_id, locked, can_touch_cycle, WithdrawOp::Move).await?
                || has_live_records(&mut *conn, document_id, false).await?)
        {
            // no import reads the file, so nothing would bring back what a person saved from it
            return Err(Error::Review(SAVED_FROM_FILE.into()));
        }
    }
    if has_agent_readings(&mut *conn, document_id).await? {
        // an import reads the file again, but not what an agent read in it. Access first, as above
        withdraws_cycle_records(&mut *conn, document_id, locked, can_touch_cycle, WithdrawOp::Move).await?;
        return Err(Error::Review(SAVED_FROM_FILE.into()));
    }
    // Capture pending family observations (and their failed import checks) before dismissing open
    // items so a card move only reroutes prior publications and pending items, never rejected-only ones.
    let pending_family =
        ownhealth_core::family::intake::pending_before_move(&mut *conn, document_id, skip_item).await?;
    let open: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and status = 'open' and id is distinct from $2 order by id",
    )
    .bind(document_id)
    .bind(skip_item)
    .fetch_all(&mut *conn)
    .await?;
    for item_id in open {
        dismiss(
            &mut *conn,
            item_id,
            user_id,
            Some(ownhealth_core::documents::MOVED_WITH_DOCUMENT),
        )
        .await?;
    }
    if doc.doc_type.as_deref() == Some("genomics") {
        return Err(Error::Review(
            "a genome-facts file cannot move; retract it and upload it to the right profile".into(),
        ));
    }
    // the file's stay on the old profile ends as a move, before its facts are withdrawn; the shared
    // relatives it fed are checked for conflicts once it stops counting (#305 review round 4)
    let mut fed = ownhealth_core::family::intake::fed_ancestors(&mut *conn, document_id).await?;
    ownhealth_core::family::intake::close(&mut *conn, document_id, "moved").await?;
    retract_locked_document_facts(
        &mut *conn,
        document_id,
        ownhealth_core::documents::MOVED_WITH_DOCUMENT,
        locked,
        can_touch_cycle,
        WithdrawOp::Move,
    )
    .await?;
    sqlx::query("update document set profile_id = $1, identity_match = null where id = $2")
        .bind(profile_id)
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    // a person placed the file here: that decision stands in for the identity check of its
    // relatives' shared route on the new profile (#305 review round 2, finding 7)
    ownhealth_core::family::intake::mark_placed(&mut *conn, document_id, profile_id).await?;
    if !replayed && doc.status == "active" {
        // no job reads an active card's bundle again: its relatives route on the new profile now
        // (retracted documents stay retracted without reopening placements)
        let routed =
            ownhealth_core::family::intake::reroute_document_with(&mut *conn, document_id, profile_id, &pending_family)
                .await?;
        for r in routed {
            if let ownhealth_core::family::intake::Routed::Published { ancestor, .. } = r {
                let pair = (doc.household_id, ancestor);
                if !fed.contains(&pair) {
                    fed.push(pair);
                }
            }
        }
    }
    // after the move, and after a card's relatives route again: values the moved file decided may
    // now disagree with nobody to choose, and any destination target it published to is reconciled too
    ownhealth_core::family::intake::flag_fed(&mut *conn, &fed).await?;
    // the new profile's key must open the files before the re-import reads them
    ownhealth_core::documents::rekey_document(&mut *conn, blobs, locked, document_id, doc.profile_id, Some(profile_id))
        .await?;
    if !replayed && shc_only {
        // Family-only SMART Health Cards (every document_source channel is `shc`) were already
        // rerouted above; queuing `import.pdf` would treat the card as an unreadable PDF and open
        // a `pending_document` item that blocks any subsequent move. A file that also arrived
        // through a non-`shc` channel is a photo (uploaded normally and later scanned as a card), and
        // still queues `import.pdf` so it is read again on the destination profile. Pasted text and a
        // card file arrive as a card only, and no import reads them.
        return Ok(None);
    }
    let Some(kind) = kind else {
        return Ok(None);
    };
    let key = format!("{kind}:{document_id}:{profile_id}");
    // a run of an earlier move to this profile that is still marked running may have read the document
    // before this move (its work commits before it is marked done): one more run is queued after it
    ownhealth_ingest_structured::retract::queue_after(
        conn,
        kind,
        &key,
        &json!({
            "document_id": document_id.to_string(),
            "profile_id": profile_id.to_string(),
            "household_id": doc.household_id.to_string(),
            "force": true,
        }),
    )
    .await
}

// ------------------------------------------------------------------ checks ----

fn inside(inner: &[f64; 4], outer: &[f64; 4], pad: f64) -> bool {
    inner[0] >= outer[0] - pad && inner[1] >= outer[1] - pad && inner[2] <= outer[2] + pad && inner[3] <= outer[3] + pad
}

fn row_checks(row: &Row, page: &PageModel, uncertain_visibility: bool) -> Vec<Check> {
    let mut checks = Vec::new();
    let value = row.cells.get("value");
    let rb = row.bbox();
    let grounded = value
        .and_then(|v| v.bbox.filter(|_| !v.text.is_empty()))
        .is_some_and(|b| inside(&b, &rb, GROUND_PAD));
    let grounding_failure = if !grounded {
        Some("no value token inside the row")
    } else if uncertain_visibility {
        Some("the report has text whose visibility needs confirmation")
    } else {
        None
    };
    checks.push(Check {
        name: "grounding".into(),
        ok: grounding_failure.is_none(),
        reason: grounding_failure.map(|_| "not_grounded".into()),
        detail: grounding_failure.map(String::from),
    });
    let name = row.cells.get("name");
    let on_line = match (
        name.filter(|n| !n.text.is_empty()).and_then(|n| n.bbox),
        value.and_then(|v| v.bbox),
    ) {
        (Some(n), Some(v)) => n[3].min(v[3]) - n[1].max(v[1]) > 0.0,
        _ => false,
    };
    checks.push(Check {
        name: "name_on_line".into(),
        ok: on_line,
        reason: (!on_line).then(|| "name_not_on_line".into()),
        detail: None,
    });
    let row_text = row
        .cells
        .0
        .iter()
        .map(|(_, c)| c.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let hidden_inside = page
        .words
        .iter()
        .any(|w| w.hidden.as_deref().is_some_and(|kind| kind != UNCERTAIN_VISIBILITY) && inside(&w.bbox(), &rb, 0.0));
    let hits = injection_hits(&row_text);
    if !hits.is_empty() || hidden_inside {
        checks.push(Check {
            name: "injection".into(),
            ok: false,
            reason: Some("possible_injection".into()),
            detail: Some(if hidden_inside {
                "hidden text inside the row".into()
            } else {
                hits.join(", ")
            }),
        });
    }
    checks
}

/// The one rule for how much of a reading's collection time the report states. A collection date
/// printed without a clock reads as midnight: level 3 cannot tell two draws apart. A printed 00:00 is
/// a time. A clock in another zone keeps its date only. With no collection date the fallback date
/// states no timing, and with no date at all the reading is undated: its date would be invented.
pub(crate) fn printed_timing(cls: &crate::classify::Classification) -> (EffectivePrecision, PrintedTiming) {
    match (cls.collected_at, cls.collected_clock) {
        (None, _) if cls.reported_at.is_none() => (EffectivePrecision::Unspecified, PrintedTiming::Undated),
        (None, _) => (EffectivePrecision::Unspecified, PrintedTiming::Date),
        (Some(_), PrintedClock::Utc) => (EffectivePrecision::Exact, PrintedTiming::Exact),
        (Some(_), PrintedClock::OtherZone) => (EffectivePrecision::Date, PrintedTiming::ClockDropped),
        (Some(_), PrintedClock::None) => (EffectivePrecision::Date, PrintedTiming::Date),
    }
}

/// The stored date of the document's rows, its dates check and its `flags.dates`.
fn effective_at(ext: &Extraction, profile: &Profile) -> (DateTime<FixedOffset>, Check, Option<Value>) {
    let (when, check, dates) = date_check(&ext.cls, profile.birth_date);
    let eff = when.map_or_else(|| Utc::now().fixed_offset(), |w| w.and_utc().fixed_offset());
    (eff, check, dates)
}

/// The collection instant of a classified page (its report date when no collection date is printed),
/// the import's `dates` check on it, and the document's `flags.dates` (#453). A failed check says
/// each problem in English in `detail`; its codes ([`crate::classify::Classification::date_problems`])
/// go to `flags.dates.problems`. None when the dates pass: the document then keeps no `flags.dates`.
/// The two readings of an unclear order live only in `flags.date_order` (#438).
pub(crate) fn date_check(
    c: &crate::classify::Classification,
    profile_birth: Option<chrono::NaiveDate>,
) -> (Option<NaiveDateTime>, Check, Option<Value>) {
    let when = c.collected_at.or(c.reported_at);
    let problems = c.date_problems(profile_birth, Utc::now().naive_utc());
    if problems.is_empty() {
        return (when, Check::pass("dates"), None);
    }
    let detail = if problems.contains(&"date_missing") && (problems.len() == 1 || c.short_year_date) {
        if c.short_year_date {
            crate::classify::SHORT_YEAR_NO_DATE.to_string()
        } else {
            crate::classify::date_problem_text("date_missing").to_string()
        }
    } else {
        // a page that mixes formats names no other problem, and its rows can have no date all the same (#648)
        let missing = (when.is_none() && !problems.contains(&"date_missing")).then_some("date_missing");
        problems
            .iter()
            .copied()
            .chain(missing)
            .map(crate::classify::date_problem_text)
            .collect::<Vec<_>>()
            .join("; ")
    };
    (
        when,
        Check {
            name: "dates".into(),
            ok: false,
            reason: Some("date_invalid".into()),
            detail: Some(detail),
        },
        Some(json!({"problems": problems})),
    )
}

fn report_key(ext: &Extraction, sample_hash: Option<&str>, document_id: Uuid) -> String {
    let when = ext.cls.collected_at.or(ext.cls.reported_at);
    let template = ext.template.as_ref().map(|t| t.id.as_str());
    ownhealth_core::review::draw_key(template, when.map(|w| w.date()), sample_hash, document_id)
}

/// The columns of an existing observation the edition and duplicate checks compare.
pub(crate) struct OldObs {
    id: Uuid,
    status: String,
    value_num: Option<Decimal>,
    value_cmp: Option<String>,
    unit_ucum: Option<String>,
    printed_value: Option<String>,
    printed_ref_range: Option<String>,
    interpretation: Option<String>,
    printed_flag: Option<String>,
    document_id: Option<Uuid>,
    sensitive: bool,
}

fn old_obs(r: &sqlx::postgres::PgRow) -> Result<OldObs> {
    Ok(OldObs {
        id: r.try_get("id")?,
        status: r.try_get("status")?,
        value_num: r.try_get("value_num")?,
        value_cmp: r.try_get("value_cmp")?,
        unit_ucum: r.try_get("unit_ucum")?,
        printed_value: r.try_get("printed_value")?,
        printed_ref_range: r.try_get("printed_ref_range")?,
        interpretation: r.try_get("interpretation")?,
        printed_flag: r.try_get("printed_flag")?,
        document_id: r.try_get("document_id")?,
        sensitive: r.try_get("sensitive")?,
    })
}

async fn observations_of(
    conn: &mut PgConnection,
    document_id: Uuid,
    include_cited: bool,
) -> Result<HashMap<String, Vec<OldObs>>> {
    let rows = sqlx::query(
        "select id, alias_group, status, value_num, value_cmp, unit_ucum, printed_value, printed_ref_range, \
         interpretation, printed_flag, document_id, sensitivity <> '{}' as sensitive from observation \
         where status in ('current', 'provisional') and id in ( \
             select id from observation where document_id = $1 \
             union all \
             select l.observation_id from observation_link l \
                 join src s on s.id = l.src_id \
                 join candidate_row c on c.id = s.candidate_row_id and c.observation_id = l.observation_id \
                 join extraction_run r on r.id = c.extraction_run_id \
                 where $2 and l.document_id = $1 and r.document_id = $1 \
                   and c.state = 'confirmed' and r.status = 'done' and r.extractor <> 'agent' \
         )",
    )
    .bind(document_id)
    .bind(include_cited)
    .fetch_all(conn)
    .await?;
    let mut out: HashMap<String, Vec<OldObs>> = HashMap::new();
    for r in &rows {
        out.entry(r.try_get("alias_group")?).or_default().push(old_obs(r)?);
    }
    Ok(out)
}

/// Locate earlier candidates by their printed positions and follow their stored results through
/// any corrections. Prefer the earliest copy with a stored result at each position.
async fn copy_observations(
    conn: &mut PgConnection,
    document_ids: &[Uuid],
    config_hash: &[u8],
) -> Result<Vec<(i32, Vec<f32>, Uuid)>> {
    Ok(sqlx::query_as(
        "with recursive versions as ( \
             select c.page_no, c.bbox, r.document_id, r.started_at, o.id, o.status, o.recorded_at \
             from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
             join observation o on o.id = c.observation_id \
             where r.document_id = any($1) and r.status = 'done' and r.extractor <> 'agent' and r.config_hash = $2 \
             union all \
             select v.page_no, v.bbox, v.document_id, v.started_at, o.id, o.status, o.recorded_at \
             from versions v join observation o on o.supersedes = v.id \
         ) \
         select distinct on (page_no, bbox) page_no, bbox, id from versions \
         where status in ('current', 'provisional') \
         order by page_no, bbox, array_position($1, document_id), started_at desc, recorded_at desc, id",
    )
    .bind(document_ids)
    .bind(config_hash)
    .fetch_all(conn)
    .await?)
}

/// Find every preceding report with matching native page layers and extraction settings.
async fn matching_copies(
    conn: &mut PgConnection,
    doc: &Doc,
    profile_id: Uuid,
    ext: &Extraction,
    sample_hash: Option<&str>,
    effective_at: &DateTime<FixedOffset>,
) -> Result<Vec<Uuid>> {
    let pages = ext.pdf.pages.len() as i32;
    if pages == 0 || !ext.pending_pages.is_empty() {
        return Ok(Vec::new());
    }
    // words_blob hashes the stored layer JSON, including the engine version.
    Ok(sqlx::query_scalar(
        "select d.id from document d \
         where d.profile_id = $1 and d.id <> $2 and d.status = 'active' and d.collected_at::date = $3 \
           and d.created_at <= $4 and d.identity_match = 'matched' and d.pages = $5 \
           and (d.flags->>'sample_hash') is not distinct from $6 \
           and (select r.config_hash from extraction_run r \
                where r.document_id = d.id and r.status = 'done' and r.extractor <> 'agent' \
                order by r.finished_at desc nulls last, r.started_at desc, r.id desc limit 1) = $7 \
           and (select count(*) from document_page a join document_page b on a.page_no = b.page_no \
                where a.document_id = $2 and b.document_id = d.id and a.text_layer_ok and b.text_layer_ok \
                  and a.words_blob = b.words_blob and a.phash is not distinct from b.phash) = $5 \
         order by d.created_at, d.id",
    )
    .bind(profile_id)
    .bind(doc.id)
    .bind(effective_at.date_naive())
    .bind(doc.created_at)
    .bind(pages)
    .bind(sample_hash)
    .bind(ext.config_hash())
    .fetch_all(conn)
    .await?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditionMatch {
    Sample,
    Overlap,
    DifferentSample,
}

/// The earlier report a document is compared with. An ordinary result counts only when ordinary results
/// alone identify the report: a check on it shows to people who may not read the sensitive ones, so it
/// must not depend on them. A sensitive result shows only to who may read it, and counts by them all.
#[derive(Clone, Copy, Default)]
struct EarlierEditions {
    ordinary: Option<(Uuid, EditionMatch)>,
    sensitive: Option<(Uuid, EditionMatch)>,
}

impl EarlierEditions {
    /// How the report that holds `old` was identified.
    fn of(&self, old: &OldObs) -> Option<EditionMatch> {
        let found = if old.sensitive { self.sensitive } else { self.ordinary };
        found.map(|(_, edition)| edition)
    }
}

/// The results of the earlier report by analyte, each kind from the report identified for it.
async fn edition_results(conn: &mut PgConnection, editions: &EarlierEditions) -> Result<HashMap<String, Vec<OldObs>>> {
    if editions.ordinary == editions.sensitive {
        return match editions.ordinary {
            Some((id, edition)) => observations_of(conn, id, edition == EditionMatch::Sample).await,
            None => Ok(HashMap::new()),
        };
    }
    let mut out: HashMap<String, Vec<OldObs>> = HashMap::new();
    for (found, sensitive) in [(editions.ordinary, false), (editions.sensitive, true)] {
        let Some((id, edition)) = found else { continue };
        for (group, results) in observations_of(&mut *conn, id, edition == EditionMatch::Sample).await? {
            let mut kept = results.into_iter().filter(|old| old.sensitive == sensitive).peekable();
            if kept.peek().is_some() {
                out.entry(group).or_default().extend(kept);
            }
        }
    }
    Ok(out)
}

/// Whether the analytes two reports share are at least half of all they hold.
fn overlaps(theirs: &BTreeSet<&String>, groups: &BTreeSet<&String>) -> bool {
    !theirs.is_empty() && !groups.is_empty() && 2 * theirs.intersection(groups).count() >= theirs.union(groups).count()
}

/// A shared sample identifies an edition. Analyte overlap suggests an edition for review.
async fn earlier_editions(
    conn: &mut PgConnection,
    doc: &Doc,
    profile_id: Uuid,
    sample_hash: Option<&str>,
    effective_at: &DateTime<FixedOffset>,
    groups: &BTreeSet<String>,
) -> Result<EarlierEditions> {
    let cands = sqlx::query(
        "select d.id, d.flags->>'sample_hash' as sh from document d \
         where d.profile_id = $1 and d.id <> $2 and d.status = 'active' and d.collected_at::date = $3 \
         and d.created_at <= $4 order by d.created_at desc, d.id",
    )
    .bind(profile_id)
    .bind(doc.id)
    .bind(effective_at.date_naive())
    .bind(doc.created_at)
    .fetch_all(&mut *conn)
    .await?;
    let groups: BTreeSet<&String> = groups.iter().collect();
    let mut found = EarlierEditions::default();
    for c in cands {
        let id: Uuid = c.try_get("id")?;
        let sh: Option<String> = c.try_get("sh")?;
        if sample_hash.is_some() && sh.as_deref() == sample_hash {
            let same = Some((id, EditionMatch::Sample));
            return Ok(EarlierEditions {
                ordinary: same,
                sensitive: same,
            });
        }
        let edition = if sample_hash.is_some() && sh.is_some() {
            EditionMatch::DifferentSample
        } else {
            EditionMatch::Overlap
        };
        let results = observations_of(&mut *conn, id, false).await?;
        let all = results.keys().collect();
        let ordinary = results
            .iter()
            .filter(|(_, held)| held.iter().any(|old| !old.sensitive))
            .map(|(group, _)| group)
            .collect();
        if found.sensitive.is_none() && overlaps(&all, &groups) {
            found.sensitive = Some((id, edition));
        }
        if found.ordinary.is_none() && overlaps(&ordinary, &groups) {
            found.ordinary = Some((id, edition));
        }
    }
    Ok(found)
}

/// The producing document or a later citation can identify the observation's sample.
async fn has_different_sample(conn: &mut PgConnection, observation_id: Uuid, sample_hash: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists ( \
             select 1 from document d join ( \
                 select document_id from observation where id = $1 \
                 union \
                 select document_id from observation_link where observation_id = $1 \
             ) sources on sources.document_id = d.id \
             where d.flags->>'sample_hash' <> $2 \
         )",
    )
    .bind(observation_id)
    .bind(sample_hash)
    .fetch_one(conn)
    .await?)
}

/// Whether the result is of a report that came in after `document_id`. A report that comes back, or whose import ran late,
/// cites no such result: its row waits, and the card names the result (#632).
async fn is_of_later_report(conn: &mut PgConnection, observation_id: Uuid, document_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from observation o join document later on later.id = o.document_id \
             join document mine on mine.id = $2 \
             where o.id = $1 and o.profile_id = mine.profile_id and later.created_at > mine.created_at)",
    )
    .bind(observation_id)
    .bind(document_id)
    .fetch_one(conn)
    .await?)
}

/// The results other documents hold for the analyte and the day of `obs`, the latest first.
pub(crate) async fn day_results(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    document_id: Uuid,
) -> Result<Vec<OldObs>> {
    let rows = sqlx::query(
        "select id, alias_group, status, value_num, value_cmp, unit_ucum, printed_value, printed_ref_range, \
         interpretation, printed_flag, document_id, sensitivity <> '{}' as sensitive from observation \
         where profile_id = $1 and alias_group = $2 and status in ('current', 'provisional') \
         and (effective_at at time zone 'UTC')::date = ($3 at time zone 'UTC')::date \
         and document_id is distinct from $4 order by recorded_at desc, id",
    )
    .bind(obs.profile_id)
    .bind(&obs.alias_group)
    .bind(obs.effective_at)
    .bind(document_id)
    .fetch_all(conn)
    .await?;
    rows.iter().map(old_obs).collect()
}

fn same_edition_result(old: &OldObs, new: &ObservationIn) -> bool {
    if !same_value(old, new) || old.interpretation != new.interpretation || old.printed_flag != new.printed_flag {
        return false;
    }
    if old.printed_ref_range == new.printed_ref_range {
        return true;
    }
    match (
        old.printed_ref_range
            .as_deref()
            .and_then(ownhealth_normalize::parse_titre),
        new.printed_ref_range
            .as_deref()
            .and_then(ownhealth_normalize::parse_titre),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn same_value(old: &OldObs, new: &ObservationIn) -> bool {
    if let (Some(a), Some(b)) = (old.value_num, new.value_num) {
        return a == b
            && old.value_cmp == new.value_cmp
            && old.unit_ucum.as_deref().unwrap_or("") == new.unit_ucum.as_deref().unwrap_or("");
    }
    let old_printed = old.printed_value.as_deref().unwrap_or("");
    if let (Some(a), Some(b)) = (
        ownhealth_normalize::parse_titre(old_printed),
        ownhealth_normalize::parse_titre(&new.printed_value),
    ) {
        let old_cmp = old.value_cmp.as_deref().or(a.comparator);
        let new_cmp = new.value_cmp.as_deref().or(b.comparator);
        return a.label == b.label && a.denominator == b.denominator && old_cmp == new_cmp;
    }
    let a = fold(old_printed);
    let b = fold(&new.printed_value);
    a.trim() == b.trim() && old.value_cmp == new.value_cmp
}

/// The analyte group of a pending line, while lane A can resolve one.
async fn alias_group(conn: &mut PgConnection, row: &Row, lang: &str) -> Result<Option<String>> {
    let q = ResolveQuery {
        lang,
        specimen: row.specimen.as_deref(),
        ..ResolveQuery::default()
    };
    Ok(Some(
        ownhealth_normalize::resolve_analyte(Some(conn), row.text("name"), &q)
            .await?
            .alias_group,
    ))
}

#[cfg(test)]
mod move_tests {
    use super::reimport_kind;

    #[test]
    fn a_move_queues_the_import_that_reads_the_file() {
        use ownhealth_core::documents::GARMIN_READINGS_MIME as LINES;
        for (mime, cgm, archive, job) in [
            ("application/pdf", false, false, Some("import.pdf")),
            ("image/jpeg", false, false, Some("import.pdf")),
            ("application/vnd.ant.fit", false, false, Some("import.fit")),
            ("application/vnd.sqlite3", false, false, Some("import.gadgetbridge")),
            // one mime, two kinds of file
            ("text/csv", true, false, Some("import.cgm_csv")),
            ("text/csv", false, false, None),
            (LINES, false, false, Some("import.garmin_zip")),
            (LINES, false, true, None),
        ] {
            assert_eq!(reimport_kind(mime, cgm, archive), job, "{mime} {cgm} {archive}");
        }
    }
}

#[cfg(test)]
mod same_value_tests {
    use super::*;
    use chrono::DateTime;

    fn obs_in(val: Option<Decimal>, cmp: Option<&str>, printed: &str, ucum: Option<&str>) -> ObservationIn {
        ObservationIn {
            profile_id: Uuid::nil(),
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Test".into(),
            printed_value: printed.into(),
            printed_unit: ucum.map(String::from),
            printed_ref_range: None,
            printed_flag: None,
            value_num: val,
            value_cmp: cmp.map(String::from),
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "test".into(),
            unit_ucum: ucum.map(String::from),
            value_canonical: None,
            unit_canonical: None,
            interpretation: None,
            derivation_version: "test".into(),
            effective_at: DateTime::parse_from_rfc3339("2026-03-01T00:00:00Z").expect("dt"),
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        }
    }

    #[test]
    fn same_value_distinguishes_comparators_and_matches_titres_semantically() {
        let old_10 = OldObs {
            id: Uuid::nil(),
            status: "current".into(),
            value_num: Some(Decimal::from(10)),
            value_cmp: None,
            unit_ucum: Some("mg/dL".into()),
            printed_value: Some("10".into()),
            printed_ref_range: None,
            interpretation: None,
            printed_flag: None,
            document_id: None,
            sensitive: false,
        };
        let new_lt10 = obs_in(Some(Decimal::from(10)), Some("<"), "<10", Some("mg/dL"));
        assert!(!same_value(&old_10, &new_lt10), "<10 and 10 must never merge");

        let old_titre = OldObs {
            id: Uuid::nil(),
            status: "current".into(),
            value_num: None,
            value_cmp: None,
            unit_ucum: None,
            printed_value: Some("1/160".into()),
            printed_ref_range: None,
            interpretation: None,
            printed_flag: None,
            document_id: None,
            sensitive: false,
        };
        let new_titre_colon = obs_in(None, None, "1:160", None);
        assert!(same_value(&old_titre, &new_titre_colon), "1:160 and 1/160 must match");

        let new_titre_lt = obs_in(None, Some("<"), "<1/160", None);
        assert!(
            !same_value(&old_titre, &new_titre_lt),
            "<1/160 and 1/160 must not merge"
        );
    }
    #[test]
    fn equal_titres_are_an_amended_result_when_the_range_or_flag_changes() {
        let old = OldObs {
            id: Uuid::nil(),
            status: "provisional".into(),
            value_num: None,
            value_cmp: None,
            unit_ucum: None,
            printed_value: Some("1/160".into()),
            printed_ref_range: Some("<1/80".into()),
            interpretation: Some("A".into()),
            printed_flag: None,
            document_id: None,
            sensitive: false,
        };
        let mut final_report = obs_in(None, None, "1:160", None);
        final_report.printed_ref_range = Some("<1:80".into());
        final_report.interpretation = Some("A".into());
        assert!(same_edition_result(&old, &final_report));

        final_report.printed_ref_range = Some("≤1/160".into());
        assert!(same_value(&old, &final_report));
        assert!(!same_edition_result(&old, &final_report), "changed reference range");

        final_report.printed_ref_range.clone_from(&old.printed_ref_range);
        final_report.interpretation = Some("N".into());
        assert!(!same_edition_result(&old, &final_report), "changed interpretation");

        final_report.interpretation.clone_from(&old.interpretation);
        final_report.printed_flag = Some("*".into());
        assert!(!same_edition_result(&old, &final_report), "changed printed flag");
    }
}
