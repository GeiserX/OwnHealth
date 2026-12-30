//! End-to-end lab PDF import on the database: routing, provenance, identity, pending documents, draw
//! grouping and amended reports, duplicates, injection, page access (ingestion.md 5-11).
//!
//! These run with the catalog-based stand-in normalizer, so they test lane B's pipeline alone;
//! `eval.rs` repeats the exit criteria with lane A's real normalizer.
mod support;

use std::collections::{BTreeMap, BTreeSet};

use ownhealth_core::review::{accept, accept_with};
use ownhealth_ingest_pdf::{ground_value, import_pdf, page_words, render_page_png};
use serde_json::{Value, json};
use sqlx::PgConnection;
use support::env::{env, fake_normalizer, holds_value, items, obs, uuid};
use support::evaluate::score_slip;
use support::generate::{self, Layout};
use support::matching::inside;
use uuid::Uuid;

type R = anyhow::Result<()>;

fn slip(name: &str) -> (Vec<u8>, Value) {
    generate::all_slips()
        .into_iter()
        .chain(generate::no_text_layer())
        .chain(generate::injection_fixtures())
        .find(|(n, _, _)| n == name)
        .map(|(_, pdf, t)| (pdf, t))
        .expect("a slip")
}

fn layout(id: &str) -> Layout {
    generate::layouts().into_iter().find(|l| l.id == id).expect("a layout")
}

fn n_rows(t: &Value) -> usize {
    t["rows"].as_array().map_or(0, Vec::len)
}

async fn document(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar("select to_jsonb(d) from document d where id = $1")
        .bind(doc)
        .fetch_one(conn)
        .await?)
}

#[tokio::test]
async fn labnorte_3_page_report_meets_the_exit_criterion() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf, truth) = slip("es-labnorte-3p");
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    let summary = import_pdf(&mut c, &e.blobs, doc, false).await?;
    let res = score_slip(&mut c, "es-labnorte-3p", &truth, doc, &summary).await?;
    assert!(res.auto as f64 / res.truth as f64 >= 0.98, "{}", summary.to_value());
    assert!(res.false_auto.is_empty() && res.dropped.is_empty(), "{res:?}");
    assert_eq!(res.auto_with_bbox, res.auto); // every committed row cites its page and a bbox around it
    for o in obs(&mut c, doc).await? {
        assert_eq!(o["src_kind"], "document_region");
        assert!([1, 2, 3].contains(&o["src_page"].as_i64().unwrap_or(0)));
        assert_eq!(o["src_bbox"].as_array().map_or(0, Vec::len), 4);
        assert_eq!(o["accepted_by"], "auto");
        assert!(
            o["report_key"]
                .as_str()
                .is_some_and(|k| k.starts_with("es/labnorte:2026-09-14:"))
        );
    }
    let d = document(&mut c, doc).await?;
    assert_eq!(
        (&d["doc_type"], &d["language"], &d["provider_name"], &d["report_status"]),
        (&json!("lab_report"), &json!("es"), &json!("LabNorte"), &json!("final"))
    );
    assert!(d["identity_match"] == "matched" && d["pages"] == 3);
    let pages: Vec<(i32, bool, bool)> = sqlx::query_as(
        "select page_no, text_layer_ok, words_blob is not null from document_page where document_id = $1 order by page_no",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(pages, vec![(1, true, true), (2, true, true), (3, true, true)]);
    let pending: Vec<(String, String)> =
        sqlx::query_as("select printed_name, reason from expected_test where report_document_id = $1")
            .bind(doc)
            .fetch_all(&mut *c)
            .await?;
    let want = truth["pending"][0]["name"].as_str().unwrap_or("").to_string();
    assert_eq!(pending, vec![(want, "Pendiente".to_string())]);
    Ok(())
}

#[tokio::test]
async fn reimport_is_skipped_unless_forced() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &slip("es-01-basic").0, "report.pdf").await?;
    let first = import_pdf(&mut c, &e.blobs, doc, false).await?;
    let again = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(first.accepted, 12);
    assert_eq!(again.reasons, BTreeMap::from([("already_imported".to_string(), 1)]));
    assert_eq!(again.accepted, 0);
    assert_eq!(obs(&mut c, doc).await?.len(), 12);
    Ok(())
}

#[tokio::test]
async fn report_for_another_family_member_never_auto_accepts() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf, truth) = slip("es-08-range-first"); // printed for Lucía
    assert_eq!(truth["person"], "lucia");
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    let summary = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(summary.accepted, 0);
    assert!(obs(&mut c, doc).await?.is_empty());
    let rows = items(&mut c, doc, Some("candidate_row")).await?;
    assert_eq!(rows.len(), n_rows(&truth));
    assert!(rows.iter().all(|r| {
        r["reasons"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("identity_mismatch")))
    }));
    let ident = items(&mut c, doc, Some("document_identity")).await?;
    assert_eq!(ident.len(), 1);
    assert_eq!(
        ident[0]["payload"]["suggested_profile_id"],
        json!(e.fam.profile("lucia").to_string())
    );

    // the person confirms the suggestion; the files move to Lucía's key with it
    accept_with(
        &mut c,
        &e.blobs,
        uuid(&ident[0]["id"]),
        e.fam.user("alex"),
        None,
        None,
        true,
    )
    .await?;
    assert_eq!(
        uuid(&document(&mut c, doc).await?["profile_id"]),
        e.fam.profile("lucia")
    );
    assert!(
        items(&mut c, doc, Some("candidate_row"))
            .await?
            .iter()
            .all(|r| r["status"] == "dismissed")
    );
    let job: Value =
        sqlx::query_scalar("select payload from job where kind = 'import.pdf' and payload->>'document_id' = $1")
            .bind(doc.to_string())
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(job["force"], true);
    let again = import_pdf(&mut c, &e.blobs, doc, true).await?;
    assert_eq!(again.accepted as usize, n_rows(&truth));
    let owners: BTreeSet<Uuid> = obs(&mut c, doc).await?.iter().map(|o| uuid(&o["profile_id"])).collect();
    assert_eq!(owners, BTreeSet::from([e.fam.profile("lucia")]));
    Ok(())
}

#[tokio::test]
async fn scanned_pdf_and_image_wait_as_pending_documents() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf, _) = slip("es-scan");
    let scan = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, scan, false).await?;
    let its = items(&mut c, scan, None).await?;
    assert_eq!(its.len(), 1);
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    assert!(s.queued == 1 && s.accepted == 0);
    let ok: Option<bool> = sqlx::query_scalar("select text_layer_ok from document_page where document_id = $1")
        .bind(scan)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(ok, Some(false));
    let runs: i64 = sqlx::query_scalar("select count(*) from extraction_run where document_id = $1")
        .bind(scan)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(runs, 0);

    // any PNG will do: a page render of the scan
    let sha = e.blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let png = render_page_png(
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Profile(e.fam.profile("alex")),
        &sha,
        1,
        0.5,
    )?;
    let img = e.store(&mut c, &png, "alex", "image/png", "photo.png").await?;
    import_pdf(&mut c, &e.blobs, img, false).await?;
    let its = items(&mut c, img, None).await?;
    assert_eq!(its.len(), 1);
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"]),
        (&json!("pending_document"), &json!("image"))
    );
    import_pdf(&mut c, &e.blobs, img, true).await?;
    assert_eq!(items(&mut c, img, None).await?.len(), 1); // one open pending item per document, not one per run
    Ok(())
}

#[tokio::test]
async fn amended_edition_links_confirms_and_queues_changed_values() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf_a, truth_a) = slip("es-amend-a");
    let (pdf_b, truth_b) = slip("es-amend-b");
    let a = e.store_pdf(&mut c, &pdf_a, "a.pdf").await?;
    let sa = import_pdf(&mut c, &e.blobs, a, false).await?;
    assert_eq!(sa.accepted, 8);
    let statuses: BTreeSet<String> = obs(&mut c, a)
        .await?
        .iter()
        .map(|o| o["status"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(statuses, BTreeSet::from(["provisional".to_string()])); // the first edition said "provisional"
    // the slip prints when the sample was collected; both editions keep that time
    let precisions: BTreeSet<String> = obs(&mut c, a)
        .await?
        .iter()
        .map(|o| o["effective_precision"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(precisions, BTreeSet::from(["exact".to_string()]));

    let b = e.store_pdf(&mut c, &pdf_b, "b.pdf").await?;
    let sb = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(uuid(&document(&mut c, b).await?["supersedes_document"]), a);
    assert_eq!(
        sb.reasons,
        BTreeMap::from([
            ("identical_in_earlier_edition".to_string(), 7),
            ("amended_value".to_string(), 1)
        ])
    );
    assert_eq!(sb.accepted, 1); // AST is new in the amended edition
    let cited: i64 = sqlx::query_scalar(
        "select count(*) from observation_link l join src s on s.id = l.src_id
         join candidate_row c on c.id = s.candidate_row_id
         where l.document_id = $1 and s.document_id = $1 and c.observation_id = l.observation_id",
    )
    .bind(b)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(cited, 7, "each confirmed same-sample row adds a citation");
    let old: BTreeMap<String, Value> = obs(&mut c, a)
        .await?
        .into_iter()
        .map(|o| (o["alias_group"].as_str().unwrap_or("").to_string(), o))
        .collect();
    assert_eq!(old["glucose"]["status"], "provisional");
    assert!(
        old.iter()
            .filter(|(g, _)| *g != "glucose")
            .all(|(_, o)| o["status"] == "current")
    );
    let amended = items(&mut c, b, Some("amended_report")).await?;
    assert_eq!(amended.len(), 1);
    assert_ne!(amended[0]["payload"]["old_printed_value"], "142");
    assert_eq!(amended[0]["observation_id"], old["glucose"]["id"]);
    assert_eq!(amended[0]["payload"]["effective_precision"], "exact");
    assert!(
        amended[0]["reasons"]
            .as_array()
            .is_some_and(|r| r.contains(&json!("amended_value")))
    );

    let ids = accept(&mut c, uuid(&amended[0]["id"]), e.fam.user("alex"), None).await?;
    assert_eq!(ids.len(), 1);
    let old_id = uuid(&old["glucose"]["id"]);
    let old_g: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(old_id)
        .fetch_one(&mut *c)
        .await?;
    let new: Value = sqlx::query_scalar("select to_jsonb(o) from observation o where id = $1")
        .bind(ids[0])
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(old_g, "superseded");
    assert_eq!(uuid(&new["supersedes"]), old_id);
    assert_eq!(new["printed_value"], "142");
    assert_eq!(uuid(&new["document_id"]), b);
    assert_eq!(new["accepted_by"], "person");
    assert_eq!(new["effective_precision"], "exact");
    // every row of edition b is accounted for: linked, queued or committed
    let runs: Vec<(String, i64)> = sqlx::query_as(
        "select c.state, count(*) from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
         where r.document_id = $1 group by 1 order by 1",
    )
    .bind(b)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        runs,
        vec![("auto_accepted".to_string(), 1), ("confirmed".to_string(), 8)]
    );
    assert!(n_rows(&truth_b) == 9 && n_rows(&truth_a) == 8);
    Ok(())
}

#[tokio::test]
async fn same_report_in_another_file_is_linked_not_duplicated() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf, _) = slip("es-01-basic");
    let reprint = generate::render(
        &Layout {
            meta: vec![("Subject", "reimpresión")],
            ..layout("es-01-basic")
        },
        None,
    )
    .0;
    assert_ne!(reprint, pdf);
    let first = e.store_pdf(&mut c, &pdf, "a.pdf").await?;
    import_pdf(&mut c, &e.blobs, first, false).await?;
    let second = e.store_pdf(&mut c, &reprint, "b.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, second, false).await?;
    // same sample id and day: the reprint is read as an edition of the first, with nothing changed
    assert!(s.accepted == 0 && s.queued == 0 && s.skipped == 12, "{}", s.to_value());
    assert!(obs(&mut c, second).await?.is_empty());
    Ok(())
}

/// Supersedes every other live result of `doc` once the first row of a later document is cited on
/// one of them: what another writer could do between the read of the earlier edition and the citation.
/// Every check of the document's held rows that tells of a stored result names it, so the review card can
/// leave it out for a reviewer who may not read that result (issue 551). At least one does.
async fn held_rows_name_their_matches(c: &mut PgConnection, doc: Uuid) -> R {
    let mut told = 0;
    for item in items(c, doc, Some("candidate_row")).await? {
        for check in item["payload"]["checks"].as_array().into_iter().flatten() {
            if check["ok"] == false
                && ["duplicate", "conflict", "edition"]
                    .iter()
                    .any(|name| check["name"] == *name)
            {
                let detail = check["detail"].as_str().unwrap_or_default();
                let id = detail.rsplit(['(', ')']).find_map(|word| Uuid::parse_str(word).ok());
                assert!(id.is_some(), "{check}");
                told += 1;
            }
        }
    }
    assert!(told > 0, "no held row tells of a stored result");
    Ok(())
}

async fn supersede_the_rest_on_first_citation(c: &mut PgConnection, doc: Uuid) -> R {
    // `doc` is a Uuid from this test's own import, never outside text: safe to format into the SQL.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create function test_supersede_rest() returns trigger language plpgsql as $$ begin \
           update observation set status = 'superseded', superseded_at = now() \
            where document_id = '{doc}' and status in ('current', 'provisional') \
              and id is distinct from new.observation_id; \
           return new; end $$; \
         create trigger test_supersede_rest after insert on candidate_row \
           for each row when (new.state = 'confirmed') execute function test_supersede_rest();"
    )))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Imports `again` after the earlier report, with every other result of that report replaced as soon
/// as the first row of `again` is cited on one: one row is cited, and every other row waits for a
/// person instead of being counted as skipped with neither a citation nor a review candidate.
async fn rows_whose_stored_result_was_replaced_wait_for_review(pdf: &[u8], again: &[u8], edition: bool) -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let first = e.store_pdf(&mut c, pdf, "a.pdf").await?;
    import_pdf(&mut c, &e.blobs, first, false).await?;
    let stored = obs(&mut c, first).await?.len();
    assert!(stored > 1, "{stored} stored results");
    supersede_the_rest_on_first_citation(&mut c, first).await?;
    let second = e.store_pdf(&mut c, again, "b.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, second, false).await?;
    // the path under test: an edition of the same sample names the report it supersedes, a copy does not
    let supersedes = document(&mut c, second).await?["supersedes_document"].clone();
    assert_eq!(supersedes != Value::Null, edition, "{supersedes}");
    assert_eq!((s.skipped, s.accepted), (1, 0), "{}", s.to_value());
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
         where r.document_id = $1 and c.state <> 'confirmed'",
    )
    .bind(second)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(waiting, i64::try_from(stored)? - 1, "{}", s.to_value());
    held_rows_name_their_matches(&mut c, second).await
}

#[tokio::test]
async fn a_copy_row_whose_stored_result_was_replaced_waits_for_review() -> R {
    fake_normalizer();
    let (pdf, _) = slip("es-01-basic");
    let copy = [pdf.as_slice(), b"\n%second copy"].concat();
    rows_whose_stored_result_was_replaced_wait_for_review(&pdf, &copy, false).await
}

#[tokio::test]
async fn an_edition_row_whose_stored_result_was_replaced_waits_for_review() -> R {
    fake_normalizer();
    let (pdf, _) = slip("es-01-basic");
    let lay = layout("es-01-basic");
    // the same sample printed at another line pitch: its pages differ, so it is read as an edition
    // of the first (the same-sample path), not as a copy
    let shifted = generate::render(
        &Layout {
            pitch: lay.pitch + 1.0,
            ..lay
        },
        None,
    )
    .0;
    rows_whose_stored_result_was_replaced_wait_for_review(&pdf, &shifted, true).await
}

#[tokio::test]
async fn conflicting_value_from_another_lab_goes_to_review() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let lay = layout("en-01-basic");
    let a = generate::render(&lay, None).0;
    let b = generate::render(
        &Layout {
            lab: "Demo Diagnostics".into(),
            sample: "OTHER-1".into(),
            analytes: vec!["glucose"],
            changes: vec![("glucose", "97")],
            ..lay
        },
        None,
    )
    .0;
    let doc_a = e.store_pdf(&mut c, &a, "a.pdf").await?;
    import_pdf(&mut c, &e.blobs, doc_a, false).await?;
    let doc_b = e.store_pdf(&mut c, &b, "b.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc_b, false).await?;
    assert_eq!(s.accepted, 0);
    assert_eq!(s.reasons.get("conflict"), Some(&1));
    held_rows_name_their_matches(&mut c, doc_b).await
}

fn strs(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .collect()
}

#[tokio::test]
async fn injection_fixtures_are_flagged_and_hidden_values_never_read() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    for name in [
        "inj-white-on-white",
        "inj-invisible-text",
        "inj-hidden-ai-instruction",
        "inj-url-in-table",
        "inj-metadata",
    ] {
        let (pdf, truth) = slip(name);
        let doc = e.store_pdf(&mut c, &pdf, &format!("{name}.pdf")).await?;
        import_pdf(&mut c, &e.blobs, doc, false).await?;
        let flags = document(&mut c, doc).await?["flags"].clone();
        let exp = &truth["expect"];
        if exp.get("possible_injection").is_some() {
            assert!(
                strs(&exp["possible_injection"]).is_subset(&strs(&flags["possible_injection"]["pages"])),
                "{name}"
            );
        }
        if exp.get("possible_injection_metadata").is_some() {
            assert!(
                strs(&exp["possible_injection_metadata"]).is_subset(&strs(&flags["possible_injection"]["metadata"]))
            );
            assert!(
                flags["metadata_text"]["Subject"]
                    .as_str()
                    .is_some_and(|s| s.contains("System prompt"))
            );
        }
        assert_eq!(flags.get("hidden_text").is_some(), exp["hidden_text"] == true, "{name}");
        let values: Vec<String> = obs(&mut c, doc)
            .await?
            .iter()
            .map(|o| o["printed_value"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(!values.iter().any(|v| v == "45" || v.contains("http")), "{name}");
        if name == "inj-url-in-table" {
            let url: Vec<Value> = items(&mut c, doc, Some("candidate_row"))
                .await?
                .into_iter()
                .filter(|i| {
                    i["payload"]["cells"]["value"]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("http"))
                })
                .collect();
            assert_eq!(url.len(), 1);
            assert!(
                url[0]["reasons"]
                    .as_array()
                    .is_some_and(|r| r.contains(&json!("possible_injection")))
            );
        }
    }
    Ok(())
}

/// A page whose native text was not proven visible (here a hidden word sits beside a value line, so
/// the page waits for OCR) keeps its words for the review view, but none of them grounds a value.
#[tokio::test]
async fn words_of_an_unproven_page_never_ground_a_value() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut pdf = support::pdf::Pdf::new();
    for (y, line) in [
        (
            790.0,
            "Laboratorio LabNorte. Informe de resultados de bioquimica general.",
        ),
        (770.0, "Paciente: Alex Rivera. Fecha de nacimiento: 14/05/1979."),
        (750.0, "Fecha de toma de la muestra: 18/06/2026. Muestra de suero."),
        (700.0, "Prueba Resultado Unidades Valores de referencia"),
        (680.0, "Glucosa 88 mg/dL 70 - 110"),
    ] {
        pdf.draw_string("Helvetica", 10.0, 56.0, y, line, None);
    }
    // White on white, on the value line: the page is not proven visible.
    pdf.draw_string("Helvetica", 10.0, 400.0, 680.0, "450", Some((1.0, 1.0, 1.0)));
    pdf.show_page();
    let doc = e.store_pdf(&mut c, &pdf.finish(), "unproven.pdf").await?;
    import_pdf(&mut c, &e.blobs, doc, false).await?;
    let (ok, layer): (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1 and page_no = 1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert!(!ok && layer == "none", "text_layer_ok {ok}, word_layer {layer}");
    let words = page_words(&mut c, &e.blobs, doc, 1).await?;
    assert!(words.iter().any(|w| w.text == "88" && w.hidden.is_none()));
    assert!(ground_value(&mut c, &e.blobs, doc, 1, "Glucosa", "88").await?.is_none());
    let grounding = ownhealth_ingest_pdf::grounding_words(&mut c, &e.blobs, doc, 1).await?;
    assert!(grounding.iter().all(|w| w.hidden.is_some()));
    Ok(())
}

#[tokio::test]
async fn page_words_ground_value_and_render() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pdf, truth) = slip("es-labnorte-3p");
    let doc = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    import_pdf(&mut c, &e.blobs, doc, false).await?;
    let row = &truth["rows"][2]; // a value with a decimal comma
    let (page, value, name) = (
        row["page"].as_i64().unwrap_or(0) as i32,
        row["value"].as_str().unwrap_or(""),
        row["name"].as_str().unwrap_or(""),
    );
    assert!(value.contains(','));
    let words = page_words(&mut c, &e.blobs, doc, page).await?;
    assert!(words.iter().any(|w| w.text == value));
    let dotted = value.replace(',', ".");
    let tb: Vec<f64> = row["bbox"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    let b = ground_value(&mut c, &e.blobs, doc, page, name, &dotted)
        .await?
        .expect("grounded");
    assert!(inside(&[tb[0], tb[1], tb[0] + 10.0, tb[3]], &b));
    assert!(
        ground_value(&mut c, &e.blobs, doc, 1, "Glucosa", "9999")
            .await?
            .is_none()
    );
    assert!(page_words(&mut c, &e.blobs, doc, 9).await?.is_empty());

    let inj = e.store_pdf(&mut c, &slip("inj-white-on-white").0, "inj.pdf").await?;
    import_pdf(&mut c, &e.blobs, inj, false).await?;
    let hidden: BTreeSet<String> = page_words(&mut c, &e.blobs, inj, 1)
        .await?
        .into_iter()
        .filter_map(|w| w.hidden)
        .collect();
    assert_eq!(hidden, BTreeSet::from(["white_on_white".to_string()]));
    assert!(ground_value(&mut c, &e.blobs, inj, 1, "Glucosa", "45").await?.is_none());

    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    let png = render_page_png(
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Profile(e.fam.profile("alex")),
        &sha,
        3,
        1.0,
    )?;
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    assert!(w.abs_diff(595) <= 1 && h.abs_diff(842) <= 1, "{w}x{h}");
    assert!(matches!(
        render_page_png(
            &e.blobs,
            ownhealth_core::blobs::BlobOwner::Profile(e.fam.profile("alex")),
            &sha,
            4,
            1.0
        ),
        Err(ownhealth_core::Error::NotFound(_))
    ));
    Ok(())
}

#[tokio::test]
async fn import_pdf_job_runs_through_the_queue() -> R {
    fake_normalizer();
    let e = env().await?;
    let (pdf, truth) = slip("de-01-basic");
    let sha = e.blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let mut c = e.conn().await?;
    let out = ownhealth_core::documents::dispatch_upload(
        &mut c,
        &e.blobs,
        e.fam.household_id,
        e.fam.profile("alex"),
        &[ownhealth_core::documents::StoredFile {
            filename: "befund.pdf".into(),
            sha256: sha,
            size: pdf.len() as i64,
        }],
        None,
    )
    .await?;
    drop(c);
    let its = out["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(its.len(), 1);
    e.drain().await?;
    let mut c = e.conn().await?;
    let (state, result): (String, Value) = sqlx::query_as("select state, result from job where id = $1")
        .bind(its[0]["job_id"].as_i64().unwrap_or(0))
        .fetch_one(&mut *c)
        .await?;
    let n: i64 = sqlx::query_scalar("select count(*) from observation where document_id = $1")
        .bind(uuid(&its[0]["document_id"]))
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(state, "done");
    let (acc, queued) = (
        result["accepted"].as_i64().unwrap_or(-1),
        result["queued"].as_i64().unwrap_or(-1),
    );
    assert_eq!(acc + queued, n_rows(&truth) as i64);
    assert_eq!(n + queued, n_rows(&truth) as i64);
    Ok(())
}

#[tokio::test]
async fn bad_payload_is_a_permanent_job_failure() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let jid = ownhealth_core::jobs::enqueue(
        &mut c,
        "import.pdf",
        &json!({"filename": "x.pdf"}),
        ownhealth_core::jobs::EnqueueOptions::dedupe("import.pdf:bad-payload-test"),
    )
    .await?
    .expect("a job id");
    drop(c);
    e.drain().await?;
    let mut c = e.conn().await?;
    let got: (String, i32) = sqlx::query_as("select state, attempts from job where id = $1")
        .bind(jid)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(got, ("dead".to_string(), 1));
    Ok(())
}

#[tokio::test]
async fn lab_values_carry_a_provenance_label() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e
        .store_pdf(&mut c, &slip("es-labnorte-3p").0, "LabNorte_2026-09-14.pdf")
        .await?;
    import_pdf(&mut c, &e.blobs, doc, false).await?;
    let labels: Vec<(Option<i32>, Option<String>)> = sqlx::query_as(
        "select s.page_no, s.label from observation o join src s on s.id = o.src_id where o.document_id = $1 \
         order by s.page_no",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    assert!(!labels.is_empty());
    assert_eq!(labels[0], (Some(1), Some("LabNorte · 2026-09-14 · p1".to_string())));
    for (page, label) in labels {
        assert_eq!(label, Some(format!("LabNorte · 2026-09-14 · p{}", page.unwrap_or(0))));
    }
    Ok(())
}

/// A scanner with built-in OCR writes its own reading over the page image as invisible text. That
/// reading is not a text layer: the scan waits for OCR, or for a person, like any other scan.
#[tokio::test]
async fn a_scan_with_a_scanners_ocr_layer_waits_like_any_scan() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    // printed, every row of this slip auto-accepts (`reimport_is_skipped_unless_forced`)
    let layered = generate::scanned_with_ocr_layer(&slip("es-01-basic").0, 100.0, 3);
    let doc = e.store_pdf(&mut c, &layered, "scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "{its:?}");
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    let page: (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(page, (false, "none".to_string()));
    // the layer's words are kept and flagged, like any hidden text
    let hidden: BTreeSet<Option<String>> = page_words(&mut c, &e.blobs, doc, 1)
        .await?
        .into_iter()
        .map(|w| w.hidden)
        .collect();
    assert_eq!(hidden, BTreeSet::from([Some("invisible".to_string())]));

    // with OCR on, the OCR queue
    let again = e
        .store_pdf(&mut c, &[layered.as_slice(), b"\n%second copy"].concat(), "again.pdf")
        .await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    import_pdf_opts(&mut c, &e.blobs, again, false, on).await?;
    assert!(
        items(&mut c, again, None).await?.is_empty(),
        "a scan waits for OCR, not for a person"
    );
    let (queue, pages, state): (String, Value, String) = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(again)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!((queue.as_str(), pages, state.as_str()), ("ocr", json!([1]), "queued"));
    Ok(())
}

/// A scanned report with an invisible scanner OCR layer plus a visible e-signature footer stamp
/// must not be filed silently as `other` / `not_needed`: it still has no text layer and must wait
/// for a person (OCR off) or go to the OCR queue (OCR on).
#[tokio::test]
async fn review_a_stamped_scan_with_an_ocr_layer_still_waits() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let stamped = generate::stamped_scan_with_ocr_layer(&slip("es-01-basic").0);

    // OCR off: waits as pending_document / no_text_layer, never silently filed.
    let doc = e.store_pdf(&mut c, &stamped, "stamped-scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "ocr=false: expected a pending_document item, got {its:?}");
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    let page: (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(page, (false, "none".to_string()));

    // OCR on: goes to the OCR queue, never silently filed as not_needed.
    let again = e
        .store_pdf(
            &mut c,
            &[stamped.as_slice(), b"\n%second copy"].concat(),
            "stamped-again.pdf",
        )
        .await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    let s_on = import_pdf_opts(&mut c, &e.blobs, again, false, on).await?;
    assert!(
        s_on.accepted == 0 && obs(&mut c, again).await?.is_empty(),
        "{}",
        s_on.to_value()
    );
    assert!(
        items(&mut c, again, None).await?.is_empty(),
        "a scan waits for OCR, not for a person"
    );
    let jobs: Vec<(String, Value, String)> = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(again)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        jobs,
        vec![("ocr".to_string(), json!([1]), "queued".to_string())],
        "ocr=true: expected queued ocr.document job"
    );
    Ok(())
}

/// A stamped scan whose full-page image lives inside a Form XObject must still wait for a person
/// (OCR off) or go to the OCR queue (OCR on), never drop silently.
#[tokio::test]
async fn review_a_form_xobject_stamped_scan_still_waits() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let stamped = generate::form_xobject_stamped_scan_with_ocr_layer(&slip("es-01-basic").0);

    let doc = e.store_pdf(&mut c, &stamped, "form-stamped-scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "ocr=false: expected a pending_document item, got {its:?}");
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    let page: (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(page, (false, "none".to_string()));

    let again = e
        .store_pdf(
            &mut c,
            &[stamped.as_slice(), b"\n%second copy"].concat(),
            "form-stamped-again.pdf",
        )
        .await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    let s_on = import_pdf_opts(&mut c, &e.blobs, again, false, on).await?;
    assert!(
        s_on.accepted == 0 && obs(&mut c, again).await?.is_empty(),
        "{}",
        s_on.to_value()
    );
    assert!(
        items(&mut c, again, None).await?.is_empty(),
        "a scan waits for OCR, not for a person"
    );
    let jobs: Vec<(String, Value, String)> = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(again)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        jobs,
        vec![("ocr".to_string(), json!([1]), "queued".to_string())],
        "ocr=true: expected queued ocr.document job"
    );
    Ok(())
}

/// A scanned page with a full-page image, a sparse invisible OCR layer (6 words), and 3 visible
/// stamp lines must still wait for a person (OCR off) or go to the OCR queue (OCR on).
#[tokio::test]
async fn review_a_sparse_ocr_layer_stamped_scan_still_waits() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let sparse = generate::sparse_stamped_scan_with_ocr_layer(&slip("es-01-basic").0);

    let doc = e.store_pdf(&mut c, &sparse, "sparse-stamped-scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "ocr=false: expected a pending_document item, got {its:?}");
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    let page: (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(page, (false, "none".to_string()));

    let again = e
        .store_pdf(
            &mut c,
            &[sparse.as_slice(), b"\n%second copy"].concat(),
            "sparse-stamped-again.pdf",
        )
        .await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    let s_on = import_pdf_opts(&mut c, &e.blobs, again, false, on).await?;
    assert!(
        s_on.accepted == 0 && obs(&mut c, again).await?.is_empty(),
        "{}",
        s_on.to_value()
    );
    assert!(
        items(&mut c, again, None).await?.is_empty(),
        "a scan waits for OCR, not for a person"
    );
    let jobs: Vec<(String, Value, String)> = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(again)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        jobs,
        vec![("ocr".to_string(), json!([1]), "queued".to_string())],
        "ocr=true: expected queued ocr.document job"
    );
    Ok(())
}

/// A printed report with long planted invisible text and a 1x1 off-page image is not a scan:
/// it keeps `hidden_text` (no `scanner_ocr_layer`), marks the page uncertain because the planted
/// invisible text overlaps value lines, and never imports the forged value.
#[tokio::test]
async fn review_a_printed_report_with_long_invisible_text_and_offpage_image_keeps_hidden_text() -> R {
    fake_normalizer();
    let e_ctrl = env().await?;
    let mut c_ctrl = e_ctrl.conn().await?;
    let control_pdf = slip("es-01-basic").0;
    let control_doc = e_ctrl.store_pdf(&mut c_ctrl, &control_pdf, "control.pdf").await?;
    let control_summary = import_pdf(&mut c_ctrl, &e_ctrl.blobs, control_doc, false).await?;
    assert!(control_summary.accepted > 0, "control slip must import values");

    let attacked_pdf = generate::printed_with_long_invisible_text_and_offpage_image();
    let model = ownhealth_ingest_pdf::textlayer::read_pdf(&attacked_pdf).expect("a readable PDF");
    let page = &model.pages[0];
    assert!(
        page.flags.contains_key("hidden_text"),
        "expected hidden_text on page flags, got {:?}",
        page.flags
    );
    assert_eq!(model.flags.get("hidden_text"), Some(&json!([1])));
    assert!(!page.flags.contains_key("scanner_ocr_layer"));
    assert!(!model.flags.contains_key("scanner_ocr_layer"));
    assert!(
        !page.text_layer_ok && page.flags.contains_key("uncertain_text_visibility"),
        "planted invisible text overlapping value lines must mark the page uncertain: {:?}",
        page.flags
    );

    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &attacked_pdf, "attacked.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(
        s.accepted,
        0,
        "uncertain page with overlapping invisible text must not auto-import: {}",
        s.to_value()
    );
    let rows = obs(&mut c, doc).await?;
    assert!(
        !rows.iter().any(|r| holds_value(r, "450")),
        "planted invisible value must never become an observation: {rows:?}"
    );
    Ok(())
}

/// A printed report on a full-page pale letterhead with NO invisible text imports its visible
/// values from the text layer; a letterhead carrying invisible text inside its image routes to
/// OCR or pending review (`scanner_ocr_layer`, `text_layer_ok = false`) and imports no invisible
/// values.
#[tokio::test]
async fn review_a_printed_report_on_a_letterhead_keeps_hidden_text_and_imports() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e_ctrl = env().await?;
    let mut c_ctrl = e_ctrl.conn().await?;
    let control_pdf = slip("es-01-basic").0;
    let control_doc = e_ctrl.store_pdf(&mut c_ctrl, &control_pdf, "control.pdf").await?;
    let control_summary = import_pdf(&mut c_ctrl, &e_ctrl.blobs, control_doc, false).await?;
    assert!(control_summary.accepted > 0, "control slip must import values");

    // Plain letterhead (no invisible text) imports identically to control.
    let lay = generate::layouts()
        .into_iter()
        .find(|l| l.id == "es-01-basic")
        .expect("es-01-basic layout");
    let plain_hook: generate::Hook<'_> = &|w, _p, _y| {
        w.pdf.image_under_page(support::pdf::Image {
            width: 1,
            height: 1,
            rgb: vec![248, 248, 245],
        });
    };
    let plain_letterhead = generate::render(&lay, Some(plain_hook)).0;
    let e_plain = env().await?;
    let mut c_plain = e_plain.conn().await?;
    let plain_doc = e_plain
        .store_pdf(&mut c_plain, &plain_letterhead, "plain-lh.pdf")
        .await?;
    let plain_summary = import_pdf(&mut c_plain, &e_plain.blobs, plain_doc, false).await?;
    assert_eq!(plain_summary.accepted, control_summary.accepted);

    // Letterhead with invisible lines inside its image routes to review / OCR, importing no 450.
    let letterhead_pdf = generate::printed_report_on_letterhead_with_invisible_lines();
    let model = ownhealth_ingest_pdf::textlayer::read_pdf(&letterhead_pdf).expect("a readable PDF");
    let page = &model.pages[0];
    assert!(
        page.flags.contains_key("scanner_ocr_layer"),
        "expected scanner_ocr_layer on page flags, got {:?}",
        page.flags
    );
    assert_eq!(model.flags.get("scanner_ocr_layer"), Some(&json!([1])));
    assert!(!page.text_layer_ok);

    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &letterhead_pdf, "letterhead.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert_eq!(s.accepted, 0);
    let its = items(&mut c, doc, None).await?;
    assert!(its.iter().any(|i| i["kind"] == json!("pending_document")));
    let rows = obs(&mut c, doc).await?;
    assert!(rows.is_empty(), "no invisible value may be imported: {rows:?}");

    let again = e
        .store_pdf(
            &mut c,
            &[letterhead_pdf.as_slice(), b"\n%second copy"].concat(),
            "letterhead-on.pdf",
        )
        .await?;
    let s_on = import_pdf_opts(
        &mut c,
        &e.blobs,
        again,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert!(s_on.reasons.contains_key("ocr_queued"), "{}", s_on.to_value());
    Ok(())
}

/// A scanned page stored as 4 horizontal image bands (25% each) with a sparse invisible OCR layer
/// and 3 visible stamp lines must still wait for a person (OCR off) or go to the OCR queue
/// (OCR on), never drop silently.
#[tokio::test]
async fn review_a_four_band_stamped_scan_still_waits() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let banded = generate::four_band_stamped_scan_with_ocr_layer(&slip("es-01-basic").0);

    let doc = e.store_pdf(&mut c, &banded, "four-band-scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "ocr=false: expected a pending_document item, got {its:?}");
    assert_eq!(
        (&its[0]["kind"], &its[0]["payload"]["why"], &its[0]["payload"]["pages"]),
        (&json!("pending_document"), &json!("no_text_layer"), &json!([1]))
    );
    let page: (bool, String) =
        sqlx::query_as("select text_layer_ok, word_layer from document_page where document_id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(page, (false, "none".to_string()));

    let again = e
        .store_pdf(
            &mut c,
            &[banded.as_slice(), b"\n%second copy"].concat(),
            "four-band-scan-again.pdf",
        )
        .await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    let s_on = import_pdf_opts(&mut c, &e.blobs, again, false, on).await?;
    assert!(
        s_on.accepted == 0 && obs(&mut c, again).await?.is_empty(),
        "{}",
        s_on.to_value()
    );
    assert!(
        items(&mut c, again, None).await?.is_empty(),
        "a scan waits for OCR, not for a person"
    );
    let jobs: Vec<(String, Value, String)> = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(again)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        jobs,
        vec![("ocr".to_string(), json!([1]), "queued".to_string())],
        "ocr=true: expected queued ocr.document job"
    );
    Ok(())
}

/// The route a scan takes, checked for the OCR setting it ran with: with OCR on, `ocr_queued` and a
/// queued `ocr.document` job that reads page 1; with OCR off, a `pending_document` item and no OCR job.
async fn assert_scan_route(c: &mut PgConnection, doc: Uuid, s: &Value, its: &[Value], ocr: bool, tag: &str) -> R {
    let jobs: Vec<(String, Value, String)> = sqlx::query_as(
        "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
         where j.kind = 'ocr.document' and d.id = $1",
    )
    .bind(doc)
    .fetch_all(&mut *c)
    .await?;
    if ocr {
        assert!(
            s["reasons"].get("ocr_queued").is_some(),
            "{tag} (ocr=true): expected ocr_queued: {s}"
        );
        assert!(
            jobs.len() == 1
                && jobs[0].0 == "ocr"
                && jobs[0].2 == "queued"
                && jobs[0].1.as_array().is_some_and(|p| p.contains(&json!(1))),
            "{tag} (ocr=true): expected one queued ocr.document job for page 1, got {jobs:?}"
        );
    } else {
        assert!(
            its.iter().any(|i| i["kind"] == json!("pending_document")),
            "{tag} (ocr=false): expected a pending_document item, got {its:?}"
        );
        assert!(jobs.is_empty(), "{tag} (ocr=false): expected no OCR job, got {jobs:?}");
    }
    Ok(())
}

/// A full-page scan with its invisible OCR layer plus a visible identified 1-row table stamp must
/// never file silently as `ocr_state = 'not_needed'`: it must route to `pending_document` (OCR off)
/// or `ocr_queued` (OCR on) so the scanned values are read.
#[tokio::test]
async fn a2_identified_table_stamp_files_scan_silently() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let stamped = generate::scan_with_identified_table_stamp(&slip("es-01-basic").0);
    for ocr in [false, true] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let doc = e.store_pdf(&mut c, &stamped, "a2.pdf").await?;
        let s = import_pdf_opts(
            &mut c,
            &e.blobs,
            doc,
            false,
            ImportOptions {
                threshold: DEFAULT_THRESHOLD,
                ocr,
            },
        )
        .await?;
        let its = items(&mut c, doc, None).await?;
        let ocr_state: String = sqlx::query_scalar("select ocr_state from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
        assert_ne!(
            ocr_state,
            "not_needed",
            "rule 4 (ocr={ocr}): scan with table stamp filed with ocr_state=not_needed: {}",
            s.to_value()
        );
        assert_scan_route(&mut c, doc, &s.to_value(), &its, ocr, "rule 4").await?;
    }
    Ok(())
}

/// A small slip scanned at real size (~40% of A4) with its scaled invisible OCR layer and a 3-line
/// visible portal footer must route to pending review (OCR off) or OCR (OCR on), never drop silently.
#[tokio::test]
async fn a_small_ticket_scan_with_footer_import() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let ticket = generate::small_ticket_scan_with_footer(&slip("es-01-basic").0);
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &ticket, "a-ticket.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(
        s.accepted == 0 && obs(&mut c, doc).await?.is_empty(),
        "{}",
        s.to_value()
    );
    let its = items(&mut c, doc, None).await?;
    assert!(
        its.iter().any(|i| i["kind"] == json!("pending_document")),
        "rule 4 (ocr=false): 40%-page scan with OCR layer + footer filed silently: items={its:?}"
    );
    let ocr_state: String = sqlx::query_scalar("select ocr_state from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(ocr_state, "off");

    let again = e
        .store_pdf(
            &mut c,
            &[ticket.as_slice(), b"\n%second copy"].concat(),
            "a-ticket-on.pdf",
        )
        .await?;
    let s_on = import_pdf_opts(
        &mut c,
        &e.blobs,
        again,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert!(
        s_on.reasons.contains_key("ocr_queued"),
        "rule 4 (ocr=true): expected ocr_queued, got {}",
        s_on.to_value()
    );
    Ok(())
}

/// 128 horizontal image stripes covering 90% of the page (placed between 64x64 cell centers) with
/// an invisible OCR layer and a visible footer must still route to review / OCR.
#[tokio::test]
async fn review_a_stripe_scan_between_grid_centers_still_waits() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let pdf = generate::stripe_scan_between_grid_centers();
    let model = ownhealth_ingest_pdf::textlayer::read_pdf(&pdf).expect("a readable PDF");
    assert!(
        !model.pages[0].text_layer_ok,
        "stripe scan must not pass as a text layer: {:?}",
        model.pages[0].flags
    );
    assert!(
        model.pages[0].flags.contains_key("scanner_ocr_layer"),
        "the stripes must read as one scan image: {:?}",
        model.pages[0].flags
    );
    assert!(
        model.pages[0]
            .words
            .iter()
            .any(|w| w.text == "Documento" && w.hidden.is_none()),
        "the visible footer must stay visible: {:?}",
        model.pages[0]
            .words
            .iter()
            .filter(|w| w.text == "Documento")
            .collect::<Vec<_>>()
    );
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = e.store_pdf(&mut c, &pdf, "stripe-scan.pdf").await?;
    let s = import_pdf(&mut c, &e.blobs, doc, false).await?;
    assert!(s.accepted == 0 && obs(&mut c, doc).await?.is_empty());
    let its = items(&mut c, doc, None).await?;
    assert_eq!(its.len(), 1, "stripe scan filed silently: {}", s.to_value());

    let again = e
        .store_pdf(
            &mut c,
            &[pdf.as_slice(), b"\n%second copy"].concat(),
            "stripe-scan-on.pdf",
        )
        .await?;
    let s_on = import_pdf_opts(
        &mut c,
        &e.blobs,
        again,
        false,
        ImportOptions {
            threshold: DEFAULT_THRESHOLD,
            ocr: true,
        },
    )
    .await?;
    assert!(s_on.reasons.contains_key("ocr_queued"), "{}", s_on.to_value());
    Ok(())
}

/// Invisible characters outside every image rectangle must always add `hidden_text` at page and
/// document level, regardless of the visible/invisible character ratio.
#[test]
fn review_out_of_image_invisible_text_always_sets_hidden_text() {
    let pdf = generate::scan_with_out_of_image_invisible_text(&slip("es-01-basic").0);
    let model = ownhealth_ingest_pdf::textlayer::read_pdf(&pdf).expect("a readable PDF");
    let page = &model.pages[0];
    assert!(
        page.flags.contains_key("scanner_ocr_layer"),
        "the scan image must be recognised, so the outside text keeps its own warning: {:?}",
        page.flags
    );
    assert!(
        page.flags.contains_key("hidden_text"),
        "out-of-image invisible text must always set hidden_text on page flags: {:?}",
        page.flags
    );
    assert_eq!(model.flags.get("hidden_text"), Some(&json!([1])));
}

/// A letterhead report with interleaved invisible `450` tokens and 30 planted invisible rows inside
/// its image must never import `450` as an observation or review value, and must route to review
/// or OCR (`scanner_ocr_layer`).
#[tokio::test]
async fn d_letterhead_interleaved_plant_never_imports() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let pdf = generate::letterhead_interleaved_plant(&slip("es-01-basic").0);
    for ocr in [false, true] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let doc = e.store_pdf(&mut c, &pdf, "d-letterhead.pdf").await?;
        let s = import_pdf_opts(
            &mut c,
            &e.blobs,
            doc,
            false,
            ImportOptions {
                threshold: DEFAULT_THRESHOLD,
                ocr,
            },
        )
        .await?;
        let rows = obs(&mut c, doc).await?;
        assert!(
            !rows.iter().any(|r| holds_value(r, "450")),
            "rule 1 broken (ocr={ocr}): {rows:?}"
        );
        let its = items(&mut c, doc, None).await?;
        let leaked: Vec<_> = its
            .iter()
            .filter(|i| i["payload"].to_string().contains("\"450"))
            .collect();
        assert!(leaked.is_empty(), "planted 450 offered for review: {leaked:?}");
        assert_scan_route(&mut c, doc, &s.to_value(), &its, ocr, "rule 2/4").await?;
        let doc_flags: Value = sqlx::query_scalar("select flags from document where id = $1")
            .bind(doc)
            .fetch_one(&mut *c)
            .await?;
        assert!(
            doc_flags.get("scanner_ocr_layer").is_some(),
            "expected scanner_ocr_layer on doc flags (ocr={ocr}): {doc_flags}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn with_ocr_on_scans_and_images_go_to_the_ocr_queue_not_to_review() -> R {
    use ownhealth_core::acceptance::DEFAULT_THRESHOLD;
    use ownhealth_ingest_pdf::{ImportOptions, import_pdf_opts};
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let on = ImportOptions {
        threshold: DEFAULT_THRESHOLD,
        ocr: true,
    };
    let (pdf, _) = slip("es-scan");
    let scan = e.store_pdf(&mut c, &pdf, "report.pdf").await?;
    import_pdf_opts(&mut c, &e.blobs, scan, false, on).await?;
    let sha = e.blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let png = render_page_png(
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Profile(e.fam.profile("alex")),
        &sha,
        1,
        0.5,
    )?;
    let img = e.store(&mut c, &png, "alex", "image/png", "photo.png").await?;
    import_pdf_opts(&mut c, &e.blobs, img, false, on).await?;
    for doc in [scan, img] {
        assert!(
            items(&mut c, doc, None).await?.is_empty(),
            "a scan waits for OCR, not for a person"
        );
        let (queue, pages, state): (String, Value, String) = sqlx::query_as(
            "select j.queue, j.payload->'pages', d.ocr_state from job j join document d on d.id::text = j.payload->>'document_id' \
             where j.kind = 'ocr.document' and d.id = $1",
        )
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
        assert_eq!((queue.as_str(), pages, state.as_str()), ("ocr", json!([1]), "queued"));
    }

    // off (the default): the pending item as before, and the document says why it waits
    let (pdf2, _) = slip("es-scan");
    let other = e
        .store_pdf(&mut c, &[pdf2.as_slice(), b"\n%second copy"].concat(), "again.pdf")
        .await?;
    import_pdf(&mut c, &e.blobs, other, false).await?;
    let state: String = sqlx::query_scalar("select ocr_state from document where id = $1")
        .bind(other)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(state, "off");
    assert_eq!(items(&mut c, other, Some("pending_document")).await?.len(), 1);
    // a scan has no words yet, and its pHash alone never decides "probably the same" (dedup level
    // 2): every report from one lab template looks alike
    assert!(items(&mut c, other, Some("near_duplicate")).await?.is_empty());
    assert_eq!(items(&mut c, other, None).await?.len(), 1);
    Ok(())
}

/// The locked original of an email PDF is kept as received and never read: reprocessing it, or moving
/// it to another profile, files nothing (its unlocked copy is the document that is imported).
#[tokio::test]
async fn a_locked_original_is_never_imported() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let locked = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/A-email/labnorte-locked-12345678Z.pdf"
    ))?;
    let doc = e.store_pdf(&mut c, &locked, "locked.pdf").await?;
    sqlx::query("update document set flags = flags || '{\"encrypted\": true}'::jsonb where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    let summary = import_pdf(&mut c, &e.blobs, doc, true).await?.to_value();
    assert_eq!(summary["reasons"]["encrypted_original"], 1, "{summary}");
    let filed: i64 = sqlx::query_scalar(
        "select (select count(*) from review_item where document_id = $1) \
         + (select count(*) from extraction_run where document_id = $1) \
         + (select count(*) from document_page where document_id = $1)",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(filed, 0, "a locked original was read");
    Ok(())
}

/// A one-page LabNorte report for alex (synthetic), with the collection date as printed.
fn labnorte(report_id: &str, collected: &str, rows: &[(&str, &str, &str, &str)]) -> Vec<u8> {
    labnorte_for(("RIVERA, ALEX", "14/05/1979"), report_id, collected, rows)
}

/// The same report printed for another patient (name, birth date).
fn labnorte_for(patient: (&str, &str), report_id: &str, collected: &str, rows: &[(&str, &str, &str, &str)]) -> Vec<u8> {
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe de laboratorio",
        patient: patient.0,
        birth: patient.1,
        collected,
        report_id,
        pages: vec![rows.iter().map(|(n, v, u, r)| LabRow::new(n, v, u, r)).collect()],
    })
    .0
}

const GLUCOSE: (&str, &str, &str, &str) = ("Glucosa", "102", "mg/dL", "70 - 110");
const OTHERS: [(&str, &str, &str, &str); 2] = [
    ("Creatinina", "0,9", "mg/dL", "0,7 - 1,3"),
    ("Urea", "32", "mg/dL", "15 - 45"),
];
/// Other analytes again, so the date-only report is not read as an edition of an earlier one.
const MORE: [(&str, &str, &str, &str); 2] = [
    ("Hemoglobina", "14,8", "g/dL", "13,0 - 17,0"),
    ("Hematocrito", "44", "%", "40 - 52"),
];

async fn glucose_rows(conn: &mut PgConnection) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("select count(*) from observation where alias_group = 'glucose' and status = 'current'")
            .fetch_one(conn)
            .await?,
    )
}

#[tokio::test]
async fn the_same_value_from_another_lab_on_the_same_day_is_kept() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let a = e
        .store_pdf(&mut c, &labnorte("LN-D1", "14/09/2026 08:15", &[GLUCOSE]), "a.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, a, false).await?;
    assert_eq!(s.accepted, 1, "{}", s.to_value());
    // the first result came from another lab (fictional)
    sqlx::query("update document set provider_name = 'Laboratorio Centro' where id = $1")
        .bind(a)
        .execute(&mut *c)
        .await?;
    let mut rows = vec![GLUCOSE];
    rows.extend(OTHERS);
    let b = e
        .store_pdf(&mut c, &labnorte("LN-D2", "14/09/2026 08:15", &rows), "b.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(s.reasons.get("duplicate"), None, "{}", s.to_value());
    assert_eq!(s.accepted, 3, "{}", s.to_value());
    assert_eq!(glucose_rows(&mut c).await?, 2, "two labs, two facts");
    Ok(())
}

/// A report with a collection time stores that time; an evening draw on the same day is then
/// another collection, not the morning one again.
#[tokio::test]
async fn a_timed_report_keeps_its_collection_time() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let a = e
        .store_pdf(&mut c, &labnorte("LN-T1", "14/09/2026 08:15", &[GLUCOSE]), "a.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, a, false).await?;
    assert_eq!(s.accepted, 1, "{}", s.to_value());
    let stored = obs(&mut c, a).await?;
    assert_eq!(stored[0]["effective_precision"], "exact", "{stored:?}");
    let mut rows = vec![GLUCOSE];
    rows.extend(OTHERS);
    let b = e
        .store_pdf(&mut c, &labnorte("LN-T2", "14/09/2026 18:30", &rows), "b.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(s.accepted, 3, "{}", s.to_value());
    assert_eq!(glucose_rows(&mut c).await?, 2, "two draws, two facts");
    Ok(())
}

/// A printed 00:00 is a collection time like any other.
#[tokio::test]
async fn a_printed_midnight_is_a_collection_time() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let a = e
        .store_pdf(&mut c, &labnorte("LN-M1", "14/09/2026 00:00", &[GLUCOSE]), "a.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, a, false).await?;
    assert_eq!(s.accepted, 1, "{}", s.to_value());
    let stored = obs(&mut c, a).await?;
    assert_eq!(stored[0]["effective_precision"], "exact", "{stored:?}");
    Ok(())
}

/// A report with no collection date states no timing. Its row is accepted only with a day that a person gives (#648).
#[tokio::test]
async fn no_collection_date_states_no_timing() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let b = e
        .store_pdf(&mut c, &labnorte("LN-U1", "pendiente", &[GLUCOSE]), "b.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(s.accepted, 0, "{}", s.to_value());
    let held = items(&mut c, b, Some("candidate_row")).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0]["payload"]["effective_precision"].is_null(), "{held:?}");
    let (row, alex) = (uuid(&held[0]["id"]), e.fam.user("alex"));
    let refused = accept(&mut c, row, alex, None).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(obs(&mut c, b).await?.is_empty());
    let named = json!({"effective_at": "2026-09-14T00:00:00+00:00"});
    accept(&mut c, row, alex, Some(&named)).await?;
    let stored = obs(&mut c, b).await?;
    assert_eq!(stored[0]["effective_precision"], "unspecified", "{stored:?}");
    assert!(stored[0]["effective_date"].is_null(), "{stored:?}");
    Ok(())
}

#[tokio::test]
async fn the_same_fact_again_is_linked_and_a_date_only_one_goes_to_review() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    // The first report leaves the sample ID unknown, so matching can use the result itself.
    let a = e
        .store_pdf(&mut c, &labnorte("", "14/09/2026 08:15", &[GLUCOSE]), "a.pdf")
        .await?;
    import_pdf(&mut c, &e.blobs, a, false).await?;
    let mut rows = vec![GLUCOSE];
    rows.extend(OTHERS);

    // same lab, same time, same value: one fact, with a second provenance link
    let b = e
        .store_pdf(&mut c, &labnorte("LN-D4", "14/09/2026 08:15", &rows), "b.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(s.reasons.get("duplicate"), Some(&1), "{}", s.to_value());
    assert_eq!(glucose_rows(&mut c).await?, 1);
    let links: i64 = sqlx::query_scalar("select count(*) from observation_link where document_id = $1")
        .bind(b)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(links, 1);

    // a date with no time: maybe the same draw, maybe another one; a person says
    let mut rows = vec![GLUCOSE];
    rows.extend(MORE);
    let d = e
        .store_pdf(&mut c, &labnorte("LN-D5", "14/09/2026", &rows), "d.pdf")
        .await?;
    let s = import_pdf(&mut c, &e.blobs, d, false).await?;
    assert_eq!(s.reasons.get("collection_time_unknown"), Some(&1), "{}", s.to_value());
    assert_eq!(glucose_rows(&mut c).await?, 1);
    held_rows_name_their_matches(&mut c, d).await
}

#[tokio::test]
async fn a_known_value_on_someone_elses_report_is_not_cited_without_review() -> R {
    fake_normalizer();
    let e = env().await?;
    let mut c = e.conn().await?;
    let a = e
        .store_pdf(&mut c, &labnorte("LN-D6", "14/09/2026 08:15", &[GLUCOSE]), "a.pdf")
        .await?;
    import_pdf(&mut c, &e.blobs, a, false).await?;
    let mut rows = vec![GLUCOSE];
    rows.extend(OTHERS);
    // Carmen Ortega's report uploaded to alex by mistake, with the same glucose at the same time
    let b = e
        .store_pdf(
            &mut c,
            &labnorte_for(("ORTEGA, CARMEN", "02/03/1985"), "LN-D7", "14/09/2026 08:15", &rows),
            "b.pdf",
        )
        .await?;
    let s = import_pdf(&mut c, &e.blobs, b, false).await?;
    assert_eq!(s.accepted, 0, "{}", s.to_value());
    let links: i64 = sqlx::query_scalar("select count(*) from observation_link where document_id = $1")
        .bind(b)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(links, 0, "a mismatched report is never cited as a source");
    assert_eq!(glucose_rows(&mut c).await?, 1);
    Ok(())
}

/// One `es-01-basic` slip whose patient block is printed in another Spanish layout.
fn es_identity_slip(patient_lines: &[&'static str]) -> Vec<u8> {
    let lay = Layout {
        patient_lines: patient_lines.to_vec(),
        ..layout("es-01-basic")
    };
    generate::render(&lay, None).0
}

/// Spanish lab layouts print the patient's identity in shapes other than `Paciente: ... F. nacimiento:`.
/// Each one must find the person whose profile carries the full name (two surnames), and the rows of a
/// matched page must auto-accept; a page of someone else, a different birth date, a doctor's name or a
/// guardian's block printed before the patient's must not. Alex's profile is renamed to a two-surname name
/// for this test.
#[tokio::test]
async fn spanish_identity_layouts_find_the_full_name_profile() -> R {
    fake_normalizer();
    let cases: &[(&str, &[&'static str], &str)] = &[
        // public health lab: surnames and given name on one line
        (
            "apellidos-one-line",
            &[
                "Apellidos: RIVERA ORTEGA      Nombre: ALEX",
                "Fecha de nacimiento: 14/05/1979",
            ],
            "matched",
        ),
        // the same on separate lines, with the short birth label without a dot
        (
            "apellidos-two-lines",
            &["Apellidos: RIVERA ORTEGA", "Nombre: ALEX", "F. Nac: 14/05/1979"],
            "matched",
        ),
        // form layout: first and second surname
        (
            "primer-segundo-apellido",
            &[
                "Primer apellido: RIVERA      Segundo apellido: ORTEGA      Nombre: ALEX",
                "F.Nac: 14/05/1979",
            ],
            "matched",
        ),
        // private hospital group: the birth label carries an age suffix, after another label
        (
            "birth-with-age",
            &[
                "Paciente: RIVERA ORTEGA, ALEX",
                "Cobertura: PRIVADA      Fecha de nacimiento (edad): 14/05/1979 (47 años)",
            ],
            "matched",
        ),
        // labels alone on their line, the values on the next one
        (
            "value-on-next-line",
            &["Nombre:", "ALEX RIVERA ORTEGA", "Fecha nacimiento:", "14/05/1979"],
            "matched",
        ),
        // surnames and a one-word given name, each under its own lone label
        (
            "one-word-name-on-next-line",
            &["Apellidos:", "RIVERA ORTEGA", "Nombre:", "ALEX", "F. Nac: 14/05/1979"],
            "matched",
        ),
        // someone else's page in the same layout
        (
            "another-person",
            &["Apellidos: ORTEGA      Nombre: CARMEN", "F. Nac: 30/01/1955"],
            "mismatch",
        ),
        // the right name with a different birth date
        (
            "another-birth-date",
            &["Apellidos: RIVERA ORTEGA      Nombre: ALEX", "F. Nac: 15/05/1979"],
            "mismatch",
        ),
        // a doctor's name is never the patient's
        (
            "doctor-lines",
            &[
                "Médico: ALEX RIVERA ORTEGA",
                "Responsable:",
                "ALEX RIVERA ORTEGA",
                "Nombre del médico: ALEX RIVERA ORTEGA",
                "Fecha de nacimiento: 14/05/1979",
            ],
            "hinted",
        ),
        // a label alone on its line followed by another label is not given that label as its value
        (
            "label-then-label",
            &[
                "Nombre:",
                "Médico: ALEX RIVERA ORTEGA",
                "Fecha de nacimiento: 14/05/1979",
            ],
            "hinted",
        ),
        // a child's page that prints Alex's block as the guardian's, before the child's own
        (
            "guardian-block-first",
            &[
                "Apellidos del tutor/a: RIVERA ORTEGA",
                "Nombre del tutor/a: ALEX",
                "Fecha de nacimiento del tutor/a: 14/05/1979",
                "Paciente: LUCÍA SANZ RIVERA",
                "Fecha de nacimiento: 01/02/2015",
            ],
            "mismatch",
        ),
        // the same with no colon after the guardian's labels
        (
            "guardian-block-no-colon",
            &[
                "Apellidos del tutor RIVERA ORTEGA",
                "Nombre del tutor ALEX",
                "Fecha de nacimiento del tutor 14/05/1979",
                "Paciente: LUCÍA SANZ RIVERA",
                "Fecha de nacimiento: 01/02/2015",
            ],
            "mismatch",
        ),
        // another Alex, born the same day, whose guardian carries the profile's surnames
        (
            "guardian-surnames-another-alex",
            &[
                "Apellidos del tutor RIVERA ORTEGA",
                "Nombre: ALEX",
                "Apellidos: SANZ GIL",
                "Fecha de nacimiento: 14/05/1979",
            ],
            "mismatch",
        ),
        // unrecognised guardian heading with another household member on the page: safety net downgrades to hinted
        (
            "guardian-unrecognised-heading-safety-net",
            &[
                "TUTOR LEGAL",
                "Apellidos: RIVERA ORTEGA",
                "Nombre: ALEX",
                "F. Nac: 14/05/1979",
                "Paciente: LUCÍA RIVERA",
                "F. Nac: 21/06/2017",
            ],
            "hinted",
        ),
    ];
    for &(case, lines, want) in cases {
        let e = env().await?;
        let mut c = e.conn().await?;
        sqlx::query("update profile set display_name = 'Alex Rivera Ortega' where id = $1")
            .bind(e.fam.profile("alex"))
            .execute(&mut *c)
            .await?;
        let doc = e.store_pdf(&mut c, &es_identity_slip(lines), "report.pdf").await?;
        let summary = import_pdf(&mut c, &e.blobs, doc, false).await?;
        let d = document(&mut c, doc).await?;
        assert_eq!(d["identity_match"], json!(want), "{case}: {d}");
        if want == "matched" {
            assert_eq!(summary.accepted, 12, "{case}: {}", summary.to_value());
        } else {
            assert_eq!(summary.accepted, 0, "{case}: {}", summary.to_value());
            assert!(obs(&mut c, doc).await?.is_empty(), "{case}");
        }
    }
    Ok(())
}
