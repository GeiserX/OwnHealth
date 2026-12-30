//! Apple Health export.zip: streaming parse, samples, rollups, source priority, clinical records, ECG
//! (`tests/imports/test_apple_health.py`).

mod common;

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use common::{Env, R, ZIP, family, store_doc};
use ownhealth_core::Error;
use ownhealth_core::demo::Family;
use ownhealth_core::documents::{StoredFile, dispatch_upload};
use ownhealth_core::jobs::{JobContext, drain};
use ownhealth_core::records::active_medications;
use ownhealth_ingest_structured::apple_health::parse::ExportReader;
use ownhealth_ingest_structured::apple_health::synthetic::{
    ExportSpec, XmlStream, demo_clinical, ecg_csv, write_export_to,
};
use ownhealth_ingest_structured::apple_health::{import_apple_health, rebuild_rollups};
use ownhealth_ingest_structured::wearables::{self, Point, day_start};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;
use zip::write::SimpleFileOptions;

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or_default()
}

fn utc(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, min, 0).single().unwrap_or_default()
}

fn alex_dob() -> NaiveDate {
    d(1979, 5, 14)
}

fn end() -> NaiveDate {
    d(2026, 11, 7)
}

fn zip_of(spec: &ExportSpec) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    write_export_to(&mut buf, spec).unwrap_or_else(|e| panic!("zip: {e}"));
    buf.into_inner()
}

fn spec(days: i64) -> ExportSpec {
    ExportSpec {
        days,
        end: end(),
        birth_date: alex_dob(),
        ..ExportSpec::default()
    }
}

fn handmade_xml(records: &str, dob: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<HealthData locale=\"es_ES\">\n \
         <ExportDate value=\"2026-11-07 08:00:00 +0100\"/>\n <Me HKCharacteristicTypeIdentifierDateOfBirth=\"{dob}\"/>\n\
         {records}</HealthData>\n"
    )
}

fn handmade(records: &str) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        z.start_file("apple_health_export/export.xml", SimpleFileOptions::default())
            .unwrap_or_else(|e| panic!("{e}"));
        z.write_all(handmade_xml(records, "1979-05-14").as_bytes())
            .unwrap_or_else(|e| panic!("{e}"));
        z.finish().unwrap_or_else(|e| panic!("{e}"));
    }
    buf.into_inner()
}

fn rec(typ: &str, start: &str, end: &str, value: &str, unit: &str, device: &str) -> String {
    let dev = format!("&lt;&lt;HKDevice: 0x1&gt;, name:{device}, model:{device}&gt;");
    format!(
        " <Record type=\"{typ}\" sourceName=\"x\" unit=\"{unit}\" device=\"{dev}\" startDate=\"{start}\" \
         endDate=\"{end}\" value=\"{value}\"/>\n"
    )
}

fn sleep(start: &str, end: &str, stage: &str) -> String {
    rec(
        "HKCategoryTypeIdentifierSleepAnalysis",
        start,
        end,
        &format!("HKCategoryValueSleepAnalysis{stage}"),
        "",
        "Apple Watch",
    )
    .replace(" unit=\"\"", "")
}

/// Per device and local date: the step totals straight from the generated XML.
fn expected_steps(spec: &ExportSpec) -> HashMap<String, HashMap<NaiveDate, f64>> {
    let mut out: HashMap<String, HashMap<NaiveDate, f64>> = HashMap::new();
    let mut reader = ExportReader::new(std::io::BufReader::new(XmlStream::new(spec)));
    while let Some(s) = reader.next_sample().unwrap_or_else(|e| panic!("{e}")) {
        if s.metric == "steps" {
            let day = (s.t + Duration::minutes(i64::from(s.tz_offset_min))).date_naive();
            *out.entry(s.device.clone()).or_default().entry(day).or_default() += s.v;
        }
    }
    out
}

async fn count(conn: &mut PgConnection, sql: &str, p: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(p)
        .fetch_one(conn)
        .await?)
}

async fn series(
    conn: &mut PgConnection,
    p: Uuid,
    metric: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    resolution: &str,
) -> anyhow::Result<Vec<Point>> {
    Ok(wearables::points(
        conn,
        p,
        metric,
        since,
        until,
        resolution,
        wearables::Reader::WearablesPage,
    )
    .await?)
}

fn by_day(pts: &[Point]) -> HashMap<NaiveDate, f64> {
    pts.iter()
        .map(|p| (p.t.date_naive(), p.value.unwrap_or(f64::NAN)))
        .collect()
}

#[tokio::test]
async fn export_imports_samples_clinical_records_and_ecg() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let s = ExportSpec {
        days: 14,
        clinical: demo_clinical("Alex"),
        ecg_count: 2,
        ..spec(14)
    };
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip_of(&s), "export.zip", ZIP).await?;
    let summary = import_apple_health(&mut tx, &env.blobs, doc).await?;
    let n = count(&mut tx, "select count(*) from wearable_sample where profile_id = $1", p).await?;
    // per day: 16 Watch + 14 iPhone steps, 4 sleep stages (one Awake, skipped), in bed, resting HR, HRV; VO2max weekly
    assert_eq!(n, 14 * (16 + 14 + 3 + 1 + 1 + 1) + 2);
    assert_eq!((summary.accepted, summary.queued), (n + 2, 0)); // + the clinical lab result and prescription
    let devices: Vec<Option<String>> =
        sqlx::query_scalar("select device from wearable_source where profile_id = $1 order by device")
            .bind(p)
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(
        devices,
        vec![Some("Apple Watch".to_string()), Some("iPhone".to_string())]
    );
    // the samples are citable: one apple_health src names this export
    let cites: Vec<Option<Uuid>> =
        sqlx::query_scalar("select document_id from src where profile_id = $1 and kind = 'apple_health'")
            .bind(p)
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(cites, vec![Some(doc)]);
    let (t, tz): (DateTime<Utc>, Option<i16>) = sqlx::query_as(
        "select t, tz_offset_min from wearable_sample where profile_id = $1 and metric = 'hr_resting' order by t limit 1",
    )
    .bind(p)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!((t, tz), (utc(2026, 10, 25, 6, 5), Some(60))); // 07:05 +0100
    // clinical records follow the FHIR path, with Apple as the label
    let meds = active_medications(&mut tx, p, None, None, None, true).await?;
    assert_eq!(meds.len(), 1);
    assert_eq!(meds[0]["name"], "Cetirizine 10 mg tablet");
    assert_eq!(meds[0]["accepted_by"], "import");
    let (kind, label): (String, Option<String>) = sqlx::query_as(
        "select s.kind, s.label from observation o join src s on s.id = o.src_id \
         where o.profile_id = $1 and o.loinc = '2276-4'",
    )
    .bind(p)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(kind, "fhir_import");
    assert!(label.unwrap_or_default().starts_with("Apple Health"));
    let ecg: Vec<(String, Option<DateTime<Utc>>)> =
        sqlx::query_as("select mime, collected_at from document where profile_id = $1 and doc_type = 'ecg'")
            .bind(p)
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(ecg.len(), 2);
    assert!(ecg.iter().all(|(mime, at)| mime == "text/csv" && at.is_some()));
    let flags: Value = sqlx::query_scalar("select flags from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(flags["apple_health"]["samples"], json!(n));
    assert_eq!(
        flags["apple_health"]["not_imported"],
        json!({"skipped:sleep_awake": 14})
    );
    Ok(())
}

#[tokio::test]
async fn priority_takes_the_watch_and_never_sums_watch_and_iphone() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let s = spec(10);
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip_of(&s), "e.zip", ZIP).await?;
    import_apple_health(&mut tx, &env.blobs, doc).await?;
    let want = expected_steps(&s);
    let (since, until) = (day_start(end() - Duration::days(9)), day_start(end()));
    let pts = series(&mut tx, p, "steps", since, until, "day").await?;
    assert_eq!(pts.len(), 10);
    assert_eq!(by_day(&pts), want["Apple Watch"]);
    assert!(pts.iter().all(|pt| pt.device.as_deref() == Some("Apple Watch")));
    // the person prefers the phone: same days, the phone's totals
    let ids: HashMap<String, i16> =
        sqlx::query_as::<_, (String, i16)>("select device, id from wearable_source where profile_id = $1")
            .bind(p)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    wearables::set_priority(&mut tx, p, "steps", &[ids["iPhone"], ids["Apple Watch"]]).await?;
    let pts = series(&mut tx, p, "steps", since, until, "day").await?;
    assert_eq!(by_day(&pts), want["iPhone"]);
    // a day the Watch was not worn falls back to the next source instead of going empty
    wearables::set_priority(&mut tx, p, "steps", &[ids["Apple Watch"], ids["iPhone"]]).await?;
    let gap = end() - Duration::days(3);
    sqlx::query(
        "delete from wearable_sample where profile_id = $1 and source_id = $2 and metric = 'steps' and t >= $3 and t < $4",
    )
    .bind(p)
    .bind(ids["Apple Watch"])
    .bind(day_start(gap))
    .bind(day_start(gap + Duration::days(1)))
    .execute(&mut *tx)
    .await?;
    rebuild_rollups(&mut tx, p, Some("steps")).await?;
    let pts = series(&mut tx, p, "steps", since, until, "day").await?;
    let day: HashMap<NaiveDate, &Point> = pts.iter().map(|pt| (pt.t.date_naive(), pt)).collect();
    assert_eq!(day[&gap].device.as_deref(), Some("iPhone"));
    assert_eq!(day[&gap].value, Some(want["iPhone"][&gap]));
    assert_eq!(day[&end()].device.as_deref(), Some("Apple Watch"));
    Ok(())
}

#[tokio::test]
async fn rollup_statistics_local_day_and_sleep_on_waking() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let hr: String = (0..10)
        .map(|i| {
            let t = format!("2026-10-02 10:{:02}:00 +0200", i * 5);
            rec(
                "HKQuantityTypeIdentifierHeartRate",
                &t,
                &t,
                &(60 + i).to_string(),
                "count/min",
                "Apple Watch",
            )
        })
        .collect();
    let late = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-10-02 00:30:00 +0200",
        "2026-10-02 00:40:00 +0200",
        "120",
        "count",
        "iPhone",
    );
    let night = [
        ("2026-10-01 23:00:00 +0200", "2026-10-02 03:00:00 +0200", "AsleepCore"),
        ("2026-10-02 03:00:00 +0200", "2026-10-02 03:20:00 +0200", "Awake"),
        ("2026-10-02 03:20:00 +0200", "2026-10-02 06:50:00 +0200", "AsleepREM"),
    ]
    .iter()
    .map(|(a, b, v)| sleep(a, b, v))
    .collect::<String>();
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &handmade(&(hr + &late + &night)),
        "e.zip",
        ZIP,
    )
    .await?;
    import_apple_health(&mut tx, &env.blobs, doc).await?;
    let day = utc(2026, 10, 2, 0, 0);
    let hours = series(&mut tx, p, "hr", day, day + Duration::days(1), "hour").await?;
    assert_eq!(hours.len(), 1);
    let h = &hours[0];
    assert_eq!(h.t, utc(2026, 10, 2, 8, 0)); // 10:00 +0200
    assert_eq!(
        (h.n, h.min, h.max, h.mean, h.median),
        (10, Some(60.0), Some(69.0), Some(64.5), Some(64.5))
    );
    let r2 = |v: Option<f64>| (v.unwrap_or_default() * 100.0).round() / 100.0;
    assert_eq!((r2(h.p10), r2(h.p90)), (60.9, 68.1));
    assert!((h.coverage - 10.0 / 12.0).abs() < 1e-6); // 10 of 12 five-minute slots
    let days = series(&mut tx, p, "hr", day, day, "day").await?;
    assert_eq!(days.len(), 1);
    assert!((days[0].coverage - 1.0 / 24.0).abs() < 1e-6);
    // 00:30 local on 2 Oct is 22:30 UTC on 1 Oct: it counts on the local date
    let steps = series(&mut tx, p, "steps", day - Duration::days(1), day, "day").await?;
    assert_eq!(steps.len(), 1);
    assert_eq!((steps[0].t, steps[0].value), (day, Some(120.0)));
    // the night that ends on 2 Oct: 240 + 210 minutes asleep, the Awake stage left out, on the waking date
    let nights = series(&mut tx, p, "sleep_asleep", day - Duration::days(1), day, "day").await?;
    assert_eq!(nights.len(), 1);
    assert_eq!(
        (nights[0].t, nights[0].value, nights[0].coverage),
        (day, Some(450.0), 1.0)
    );
    Ok(())
}

/// A Watch writes many short stages; those that end before 00:00 still belong to the night that ends
/// the next morning. Two nights more than 2 h apart stay two nights.
#[tokio::test]
async fn a_night_with_stages_before_midnight_counts_whole_on_the_waking_date() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let nights = [
        sleep("2026-11-05 22:45:00 +0100", "2026-11-05 23:40:00 +0100", "AsleepCore"),
        sleep("2026-11-05 23:40:00 +0100", "2026-11-06 00:30:00 +0100", "AsleepDeep"),
        sleep("2026-11-06 00:30:00 +0100", "2026-11-06 06:45:00 +0100", "AsleepREM"),
        sleep("2026-11-06 22:30:00 +0100", "2026-11-06 23:50:00 +0100", "AsleepCore"),
        sleep("2026-11-06 23:50:00 +0100", "2026-11-07 06:30:00 +0100", "AsleepREM"),
    ]
    .concat();
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &handmade(&nights), "e.zip", ZIP).await?;
    import_apple_health(&mut tx, &env.blobs, doc).await?;
    let pts = series(
        &mut tx,
        p,
        "sleep_asleep",
        utc(2026, 11, 1, 0, 0),
        utc(2026, 11, 8, 0, 0),
        "day",
    )
    .await?;
    let got: HashMap<NaiveDate, f64> = by_day(&pts);
    assert_eq!(got, HashMap::from([(d(2026, 11, 6), 480.0), (d(2026, 11, 7), 480.0)]));
    Ok(())
}

#[tokio::test]
async fn reimport_is_idempotent_and_wrong_profile_is_refused() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let data = zip_of(&spec(5));
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "e.zip", ZIP).await?;
    // Sam's upload is stored first: in one transaction, an upload to another profile after an import's
    // rows is out of the lock order.
    let sam = fam.profile("sam");
    let doc_sam = store_doc(&mut tx, &env.blobs, &fam, "sam", &data, "e.zip", ZIP).await?;
    let first = import_apple_health(&mut tx, &env.blobs, doc).await?;
    let mut repeat = first.clone();
    repeat.reasons.insert("already_imported".into(), 1);
    assert_eq!(import_apple_health(&mut tx, &env.blobs, doc).await?, repeat);
    // a later export repeats the old samples: none counted twice
    let spec2 = ExportSpec {
        end: end() + Duration::days(1),
        ..spec(6)
    };
    let doc2 = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip_of(&spec2), "b.zip", ZIP).await?;
    let later = import_apple_health(&mut tx, &env.blobs, doc2).await?;
    assert!(later.reasons.get("duplicate").copied().unwrap_or(0) > 0);
    let total = count(&mut tx, "select count(*) from wearable_sample where profile_id = $1", p).await?;
    assert_eq!(total, first.accepted + later.accepted);
    // Alex's export uploaded to Sam's profile: the birth dates differ, nothing is written
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    match import_apple_health(&mut sp, &env.blobs, doc_sam).await {
        Err(Error::Upload(m)) => assert!(m.contains("birth date"), "{m}"),
        other => panic!("expected the birth date refusal, got {other:?}"),
    }
    sp.rollback().await?; // the job's transaction rolls back the rest
    let n = count(
        &mut tx,
        "select count(*) from wearable_sample where profile_id = $1",
        sam,
    )
    .await?;
    assert_eq!(n, 0);
    Ok(())
}

/// A stored zip of `(name, body)` members with the UTF-8 name flag cleared, as an iPhone set to
/// Spanish writes `exportación.xml` (decomposed: `o` and a combining acute).
fn unflagged_zip(members: &[(&str, &str)]) -> anyhow::Result<Vec<u8>> {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, body) in members {
        z.start_file(*name, opts)?;
        z.write_all(body.as_bytes())?;
    }
    let mut bytes = z.finish()?.into_inner();
    for (signature, flags) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
        let starts: Vec<usize> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| (w == signature).then_some(i))
            .collect();
        assert_eq!(starts.len(), members.len());
        for start in starts {
            bytes[start + flags + 1] &= !0x08;
        }
    }
    Ok(bytes)
}

#[tokio::test]
async fn a_spanish_export_imports_and_a_zip_with_two_exports_is_refused() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let records = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-11-06 10:00:00 +0100",
        "2026-11-06 10:05:00 +0100",
        "420",
        "count",
        "iPhone",
    );
    let xml = handmade_xml(&records, "1979-05-14");
    let cda = "<?xml version=\"1.0\"?>\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\"/>\n";
    let spanish = unflagged_zip(&[
        ("apple_health_export/exportacio\u{301}n_cda.xml", cda),
        ("apple_health_export/exportacio\u{301}n.xml", &xml),
    ])?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &spanish, "exportación.zip", ZIP).await?;
    // Sam's upload is stored first: in one transaction, an upload to another profile after an import's
    // rows is out of the lock order.
    let doc_sam = store_doc(&mut tx, &env.blobs, &fam, "sam", &spanish, "exportación.zip", ZIP).await?;
    let summary = import_apple_health(&mut tx, &env.blobs, doc).await?;
    assert_eq!(summary.accepted, 1);
    // the birth date in <Me> is still checked
    let mut sp = sqlx::Connection::begin(&mut *tx).await?;
    match import_apple_health(&mut sp, &env.blobs, doc_sam).await {
        Err(Error::Upload(m)) => assert!(m.contains("birth date"), "{m}"),
        other => panic!("expected the birth date refusal, got {other:?}"),
    }
    sp.rollback().await?;
    // two exports in one zip: which one is meant is unknown, so neither is read
    let two = unflagged_zip(&[
        ("apple_health_export/export.xml", &xml),
        ("apple_health_export/exportacio\u{301}n.xml", &xml),
    ])?;
    let doc_two = store_doc(&mut tx, &env.blobs, &fam, "alex", &two, "two.zip", ZIP).await?;
    match import_apple_health(&mut tx, &env.blobs, doc_two).await {
        Err(Error::Upload(m)) => assert_eq!(
            m,
            "the zip holds 2 Apple Health exports (apple_health_export/export.xml, \
             apple_health_export/exportacio\u{301}n.xml): import each export on its own"
        ),
        other => panic!("expected the two-exports refusal, got {other:?}"),
    }
    // and a zip with only the clinical-document twin has no export
    let cda_only = unflagged_zip(&[("apple_health_export/exportacio\u{301}n_cda.xml", cda)])?;
    let doc_cda = store_doc(&mut tx, &env.blobs, &fam, "alex", &cda_only, "cda.zip", ZIP).await?;
    match import_apple_health(&mut tx, &env.blobs, doc_cda).await {
        Err(Error::Upload(m)) => assert_eq!(m, "no export.xml in the zip"),
        other => panic!("expected the missing-export refusal, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_second_export_behind_many_other_xml_files_is_still_found() -> R {
    // the upload sniffer opens only the first XML members; the importer must open them all, or it
    // would import export.xml and skip the second export without a word
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let records = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-11-06 10:00:00 +0100",
        "2026-11-06 10:05:00 +0100",
        "420",
        "count",
        "iPhone",
    );
    let xml = handmade_xml(&records, "1979-05-14");
    let notes: Vec<String> = (0..20).map(|i| format!("notes/{i}.xml")).collect();
    let mut members: Vec<(&str, &str)> = vec![("apple_health_export/export.xml", &xml)];
    members.extend(notes.iter().map(|n| (n.as_str(), "<notes/>")));
    members.push(("apple_health_export/exportar.xml", &xml));
    let zip = unflagged_zip(&members)?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "many.zip", ZIP).await?;
    match import_apple_health(&mut tx, &env.blobs, doc).await {
        Err(Error::Upload(m)) => assert_eq!(
            m,
            "the zip holds 2 Apple Health exports (apple_health_export/export.xml, \
             apple_health_export/exportar.xml): import each export on its own"
        ),
        other => panic!("expected the two-exports refusal, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_second_export_whose_root_comes_late_is_still_found() -> R {
    // a long comment before <HealthData> hides the root from the first 4 KB the scan reads; the
    // importer must not take that as "no export" and import export.xml alone
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let records = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-11-06 10:00:00 +0100",
        "2026-11-06 10:05:00 +0100",
        "420",
        "count",
        "iPhone",
    );
    let xml = handmade_xml(&records, "1979-05-14");
    let late = xml.replacen("<HealthData", &format!("<!-- {} -->\n<HealthData", "x".repeat(5000)), 1);
    let zip = unflagged_zip(&[
        ("apple_health_export/export.xml", &xml),
        ("apple_health_export/exportar.xml", &late),
    ])?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "late.zip", ZIP).await?;
    match import_apple_health(&mut tx, &env.blobs, doc).await {
        Err(Error::Upload(m)) => assert_eq!(
            m,
            "the zip holds 2 Apple Health exports (apple_health_export/export.xml, \
             apple_health_export/exportar.xml): import each export on its own"
        ),
        other => panic!("expected the two-exports refusal, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_second_export_named_like_the_clinical_twin_is_still_found() -> R {
    // the upload sniffer skips *_cda.xml by name; the importer reads its root, so a HealthData file
    // under that name is a second export and the zip is refused, while the real twin is not one
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let records = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-11-06 10:00:00 +0100",
        "2026-11-06 10:05:00 +0100",
        "420",
        "count",
        "iPhone",
    );
    let xml = handmade_xml(&records, "1979-05-14");
    let cda = "<?xml version=\"1.0\"?>\n<ClinicalDocument xmlns=\"urn:hl7-org:v3\"/>\n";
    let zip = unflagged_zip(&[
        ("a/apple_health_export/export.xml", &xml),
        ("a/apple_health_export/export_cda.xml", cda),
        ("b/backup_cda.xml", &xml),
    ])?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "cda-named.zip", ZIP).await?;
    match import_apple_health(&mut tx, &env.blobs, doc).await {
        Err(Error::Upload(m)) => assert_eq!(
            m,
            "the zip holds 2 Apple Health exports (a/apple_health_export/export.xml, \
             b/backup_cda.xml): import each export on its own"
        ),
        other => panic!("expected the two-exports refusal, got {other:?}"),
    }
    Ok(())
}

/// The streaming parser keeps one event in a reused buffer: ten times more records do not grow it.
/// (Python measured this with tracemalloc; the process-level measurement is `examples/measure_memory.rs`.)
#[test]
fn parser_memory_stays_flat_as_the_file_grows() {
    let peak = |days: i64| {
        let s = ExportSpec {
            hr_every_min: 10,
            ..spec(days)
        };
        let mut reader = ExportReader::new(std::io::BufReader::new(XmlStream::new(&s)));
        let mut n = 0usize;
        while reader.next_sample().unwrap_or_else(|e| panic!("{e}")).is_some() {
            n += 1;
        }
        (n, reader.buffer_capacity())
    };
    let (small_n, small) = peak(20);
    let (big_n, big) = peak(200);
    assert!(big_n > 9 * small_n);
    assert!(big <= small.max(4096) * 2, "{small} {big}");
}

#[tokio::test]
async fn upload_dispatch_runs_the_job() -> R {
    let env = Env::new().await?;
    ownhealth_ingest_structured::register();
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    drop(c);
    let data = zip_of(&ExportSpec {
        first_name: "Sam".into(),
        birth_date: d(1981, 2, 2),
        ..spec(3)
    });
    let sha = env
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(fam.profile("sam")), &data)?;
    let mut tx = env.tx().await?;
    let out = dispatch_upload(
        &mut tx,
        &env.blobs,
        fam.household_id,
        fam.profile("sam"),
        &[StoredFile {
            filename: "export.zip".into(),
            sha256: sha,
            size: data.len() as i64,
        }],
        None,
    )
    .await?;
    tx.commit().await?;
    let items = out["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "apple_health_zip");
    let settings = env.db.settings(env.dir.path())?;
    let ctx = JobContext::new(env.db.pool.clone(), Arc::new(settings), env.blobs.clone());
    drain(&ctx, "core", 10, Some(&["import.apple_health".to_string()])).await?;
    let (state, result): (String, Option<Value>) = sqlx::query_as("select state, result from job where id = $1")
        .bind(items[0]["job_id"].as_i64())
        .fetch_one(&env.db.pool)
        .await?;
    let result = result.unwrap_or_default();
    assert_eq!(state, "done");
    assert!(result["accepted"].as_i64().unwrap_or(0) > 0);
    let n: i64 = sqlx::query_scalar("select count(*) from wearable_sample where profile_id = $1")
        .bind(fam.profile("sam"))
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(json!(n), result["accepted"]);
    Ok(())
}

/// A small zip holding one huge, highly compressible member (and a valid export.xml).
fn bomb(member: &str, size: usize) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        z.start_file("apple_health_export/export.xml", opts)
            .unwrap_or_else(|e| panic!("{e}"));
        z.write_all(handmade_xml("", "1979-05-14").as_bytes())
            .unwrap_or_else(|e| panic!("{e}"));
        z.start_file(member, opts.large_file(true))
            .unwrap_or_else(|e| panic!("{e}"));
        let chunk = vec![b'0'; 1024 * 1024];
        for _ in 0..size / chunk.len() {
            z.write_all(&chunk).unwrap_or_else(|e| panic!("{e}"));
        }
        z.finish().unwrap_or_else(|e| panic!("{e}"));
    }
    buf.into_inner()
}

#[tokio::test]
async fn an_inflating_member_stops_the_import_without_being_read() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for member in [
        "apple_health_export/electrocardiograms/ecg_2026-11-01.csv",
        "apple_health_export/clinical-records/Big.json",
    ] {
        let data = bomb(member, 50 * 1024 * 1024);
        assert!(data.len() < 1024 * 1024, "the bomb is small: {}", data.len());
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &data, "bomb.zip", ZIP).await?;
        match import_apple_health(&mut tx, &env.blobs, doc).await {
            Err(Error::Upload(m)) => assert!(m.contains("over 20 MB") || m.contains("over 5 MB"), "{m}"),
            other => panic!("expected the size refusal, got {other:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn apple_health_stops_if_document_retracted_or_moved_while_waiting_for_profile_lock() -> R {
    let env = Env::new().await?;
    let mut setup_tx = env.db.pool.begin().await?;
    let fam = family(&mut setup_tx).await?;
    let alex = fam.profile("alex");
    let sam = fam.profile("sam");
    let data = zip_of(&ExportSpec {
        days: 1,
        seed: 11,
        ..ExportSpec::default()
    });
    let doc_retract = store_doc(&mut setup_tx, &env.blobs, &fam, "alex", &data, "retract.zip", ZIP).await?;
    let data2 = zip_of(&ExportSpec {
        days: 1,
        seed: 22,
        ..ExportSpec::default()
    });
    let doc_move = store_doc(&mut setup_tx, &env.blobs, &fam, "alex", &data2, "move.zip", ZIP).await?;
    setup_tx.commit().await?;

    // Case 1: document retracted while waiting for Alex's profile lock.
    let mut hold_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *hold_tx)
        .await?;

    let pool1 = env.db.pool.clone();
    let blobs1 = env.blobs.clone();
    let t1 = tokio::spawn(async move {
        let mut tx = pool1.begin().await?;
        let summary = import_apple_health(&mut tx, &blobs1, doc_retract).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(summary)
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_locks l join pg_stat_activity a on a.pid = l.pid              where not l.granted and a.datname = current_database()",
        )
        .fetch_one(&env.db.pool)
        .await?;
        if waiting > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "import never waited on profile lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc_retract)
        .execute(&mut *hold_tx)
        .await?;
    hold_tx.commit().await?;

    let s1 = t1.await??;
    assert_eq!(s1.accepted, 0);
    assert_eq!(s1.reasons.get("not_assigned_or_retracted"), Some(&1));

    // Case 2: document moved to Sam while waiting for Alex's profile lock.
    let mut hold_tx2 = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *hold_tx2)
        .await?;

    let pool2 = env.db.pool.clone();
    let blobs2 = env.blobs.clone();
    let t2 = tokio::spawn(async move {
        let mut tx = pool2.begin().await?;
        let summary = import_apple_health(&mut tx, &blobs2, doc_move).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(summary)
    });

    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_locks l join pg_stat_activity a on a.pid = l.pid              where not l.granted and a.datname = current_database()",
        )
        .fetch_one(&env.db.pool)
        .await?;
        if waiting > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "import never waited on profile lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }

    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(doc_move)
        .execute(&mut *hold_tx2)
        .await?;
    hold_tx2.commit().await?;

    let s2 = t2.await??;
    assert_eq!(s2.accepted, 0);
    assert_eq!(s2.reasons.get("not_assigned_or_retracted"), Some(&1));

    let samples: i64 = sqlx::query_scalar("select count(*) from wearable_sample where profile_id = $1")
        .bind(alex)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(samples, 0);
    Ok(())
}

#[tokio::test]
async fn apple_health_parses_zip_before_taking_profile_lock() -> R {
    let env = Env::new().await?;
    let mut setup_tx = env.db.pool.begin().await?;
    let fam = family(&mut setup_tx).await?;
    let alex = fam.profile("alex");
    let mut bad_zip = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut bad_zip);
        z.start_file("apple_health_export/export.xml", SimpleFileOptions::default())?;
        z.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><HealthData><Record broken")?;
        z.finish()?;
    }
    let bad_zip = bad_zip.into_inner();
    let doc = store_doc(&mut setup_tx, &env.blobs, &fam, "alex", &bad_zip, "bad-xml.zip", ZIP).await?;
    setup_tx.commit().await?;

    // Hold Alex's profile FOR UPDATE without releasing it.
    let mut hold_tx = env.db.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for update")
        .bind(alex)
        .execute(&mut *hold_tx)
        .await?;

    // If ZIP parsing happens before taking the profile lock, this fails immediately with Error::Invalid
    // instead of blocking on the held profile lock and timing out.
    let mut tx = env.db.pool.begin().await?;
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        import_apple_health(&mut tx, &env.blobs, doc),
    )
    .await
    .expect("import_apple_health blocked on profile lock before parsing ZIP");
    assert!(
        matches!(res, Err(Error::Invalid(_))),
        "expected Error::Invalid, got {res:?}"
    );
    tx.rollback().await?;
    hold_tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn a_stored_apple_health_job_cannot_read_its_former_profiles_document() -> R {
    use ownhealth_core::jobs::Job;

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let doc = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "sam",
        b"intentionally unreadable zip",
        "stale.zip",
        ZIP,
    )
    .await?;
    tx.commit().await?;
    let settings = env.db.settings(env.dir.path())?;
    let ctx = JobContext::new(env.db.pool.clone(), Arc::new(settings), env.blobs.clone());
    let job = Job {
        id: 1,
        queue: "core".into(),
        kind: "import.apple_health".into(),
        payload: json!({"document_id": doc, "profile_id": fam.profile("alex"), "household_id": fam.household_id}),
        attempts: 1,
        max_attempts: 3,
        dedupe_key: None,
    };
    for cached in [true, false] {
        let flags = if cached {
            json!({"import":{"document_id":doc,"accepted":17}})
        } else {
            json!({})
        };
        sqlx::query("update document set flags = $2 where id = $1")
            .bind(doc)
            .bind(flags)
            .execute(&env.db.pool)
            .await?;
        let out = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx.clone(), job.clone())
            .await?
            .expect("stale-job summary");
        assert_eq!(out["reasons"]["not_assigned_or_retracted"], 1, "{out}");
    }
    Ok(())
}

#[tokio::test]
async fn a_fresh_apple_health_job_returns_the_saved_import_without_staging() -> R {
    use ownhealth_core::jobs::Job;

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    let zip = zip_of(&spec(1));
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "export.zip", ZIP).await?;
    let mut repeat = import_apple_health(&mut tx, &env.blobs, doc).await?.to_value();
    repeat["reasons"]["already_imported"] = json!(1);
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    // A saved import is authoritative, even if the store cannot make a staging copy now.
    let staging = env.blobs.staging_path("test")?;
    let staging = staging.parent().expect("staging directory");
    std::fs::remove_dir_all(staging)?;
    std::fs::write(staging, b"cannot create a staging file here")?;
    let ctx = JobContext::new(
        env.db.pool.clone(),
        Arc::new(env.db.settings(env.dir.path())?),
        env.blobs.clone(),
    );
    let job = Job {
        id: 1,
        queue: "core".into(),
        kind: "import.apple_health".into(),
        payload: json!({"profile_id": alex, "household_id": fam.household_id, "blob_sha256": sha}),
        attempts: 1,
        max_attempts: 3,
        dedupe_key: None,
    };
    let actual = ownhealth_ingest_structured::jobs::import_apple_health_job(ctx, job).await?;
    assert_eq!(actual, Some(repeat));
    let arrivals: i64 = sqlx::query_scalar("select count(*) from document_source where document_id = $1")
        .bind(doc)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(arrivals, 2);
    Ok(())
}

/// The open `document_identity` items of a document: (id, reasons, payload).
async fn identity_items(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<(Uuid, Vec<String>, Value)>> {
    Ok(sqlx::query_as(
        "select id, reasons, payload from review_item where document_id = $1 and kind = 'document_identity' \
         and status = 'open' order by created_at",
    )
    .bind(doc)
    .fetch_all(conn)
    .await?)
}

#[tokio::test]
async fn an_export_one_day_off_waits_for_its_owner_and_imports_once_confirmed() -> R {
    use ownhealth_ingest_structured::apple_health::{
        BIRTH_DATE_CHANGED, BIRTH_DATE_REASON, BirthDates, confirm_birth_date,
    };
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    // the phone stored the birth date one day early
    let s = ExportSpec {
        birth_date: alex_dob() - Duration::days(1),
        ..spec(3)
    };
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip_of(&s), "export.zip", ZIP).await?;
    let held = import_apple_health(&mut tx, &env.blobs, doc).await?;
    assert_eq!((held.accepted, held.queued), (0, 1));
    assert_eq!(held.reasons.get(BIRTH_DATE_REASON), Some(&1));
    let samples = "select count(*) from wearable_sample where profile_id = $1";
    assert_eq!(count(&mut tx, samples, p).await?, 0);
    let items = identity_items(&mut tx, doc).await?;
    assert_eq!(items.len(), 1);
    let (item_id, reasons, payload) = &items[0];
    assert_eq!(reasons, &vec![BIRTH_DATE_REASON.to_string()]);
    assert_eq!(payload["export_birth_date"], "1979-05-13");
    assert_eq!(payload["profile_birth_date"], "1979-05-14");
    assert_eq!(payload["suggested_profile_id"], json!(p.to_string()));
    // the document is kept, not imported: a second run files no second item
    let status: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "active");
    import_apple_health(&mut tx, &env.blobs, doc).await?;
    assert_eq!(identity_items(&mut tx, doc).await?.len(), 1);

    // the owner confirms: the same stored export is queued again, and then imports
    let item = ownhealth_core::review::get_item(&mut tx, *item_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no item"))?;
    // a reviewer who was shown another profile date confirms nothing
    let stale = BirthDates {
        export: alex_dob() - Duration::days(1),
        profile: alex_dob() + Duration::days(1),
    };
    let refused = confirm_birth_date(&mut tx, &item, fam.user("alex"), stale).await;
    assert!(
        matches!(&refused, Err(ownhealth_core::Error::Review(m)) if m == BIRTH_DATE_CHANGED),
        "{refused:?}"
    );
    let shown = BirthDates {
        export: alex_dob() - Duration::days(1),
        profile: alex_dob(),
    };
    let confirmed = confirm_birth_date(&mut tx, &item, fam.user("alex"), shown).await?;
    assert_eq!(confirmed.recorded, Some(shown));
    let job = confirmed.job;
    assert!(job.is_some());
    let payload: Value = sqlx::query_scalar("select payload from job where id = $1")
        .bind(job)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(payload["document_id"], json!(doc.to_string()));
    let done = import_apple_health(&mut tx, &env.blobs, doc).await?;
    assert!(done.accepted > 0, "{done:?}");
    assert_eq!(count(&mut tx, samples, p).await?, done.accepted);
    let identity: Option<String> = sqlx::query_scalar("select identity_match from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(identity.as_deref(), Some("matched"));
    // the profile's birth date never changes
    let born: Option<NaiveDate> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(p)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(born, Some(alex_dob()));
    Ok(())
}

#[tokio::test]
async fn an_export_two_days_off_is_still_refused() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    for days in [2, -2] {
        let s = ExportSpec {
            birth_date: alex_dob() + Duration::days(days),
            ..spec(2)
        };
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip_of(&s), "export.zip", ZIP).await?;
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        match import_apple_health(&mut sp, &env.blobs, doc).await {
            Err(Error::Upload(m)) => assert!(m.contains("birth date does not match"), "{m}"),
            other => panic!("expected the birth date refusal, got {other:?}"),
        }
        sp.rollback().await?;
        assert!(identity_items(&mut tx, doc).await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn an_export_without_a_birth_date_imports_as_before() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let records = rec(
        "HKQuantityTypeIdentifierStepCount",
        "2026-11-06 10:00:00 +0100",
        "2026-11-06 10:05:00 +0100",
        "420",
        "count",
        "iPhone",
    );
    let xml =
        handmade_xml(&records, "1979-05-14").replace(" HKCharacteristicTypeIdentifierDateOfBirth=\"1979-05-14\"", "");
    let zip = unflagged_zip(&[("apple_health_export/export.xml", &xml)])?;
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "nodob.zip", ZIP).await?;
    let summary = import_apple_health(&mut tx, &env.blobs, doc).await?;
    assert_eq!((summary.accepted, summary.queued), (1, 0));
    assert!(identity_items(&mut tx, doc).await?.is_empty());
    let identity: Option<String> = sqlx::query_scalar("select identity_match from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(identity.as_deref(), Some("missing"));
    Ok(())
}

/// Whether another transaction holds any lock on document `id` (a `FOR UPDATE NOWAIT` read fails at
/// once then).
async fn export_row_locked(pool: &sqlx::PgPool, id: Uuid) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let tried = sqlx::query("select id from document where id = $1 for update nowait")
        .bind(id)
        .execute(&mut *tx)
        .await;
    tx.rollback().await?;
    match tried {
        Ok(_) => Ok(false),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Wait until a backend waits for a lock that backend `blocker` holds.
async fn wait_behind(pool: &sqlx::PgPool, blocker: i32) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(blocker)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "nothing waited behind backend {blocker}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

/// An export with one ECG, committed, and the ECG's hash as the blob store names it.
async fn export_with_ecg(env: &Env) -> anyhow::Result<(Family, Uuid, String, String)> {
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let s = ExportSpec {
        ecg_count: 1,
        ..spec(1)
    };
    let zip = zip_of(&s);
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &zip, "export.zip", ZIP).await?;
    tx.commit().await?;
    let export = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&zip));
    let ecg = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(ecg_csv(&s, 0).as_bytes()));
    Ok((fam, doc, export, ecg))
}

/// Filing an export's ECG takes the ECG's file lock. The import takes it, with the documents the profile
/// holds for the file, before the export's row, in the lock order: while another transaction holds the
/// file (an upload of the same CSV, a removal of its copy), the import waits without holding the row.
#[tokio::test]
async fn apple_health_takes_its_ecg_file_lock_before_the_export_row() -> R {
    use ownhealth_core::lock_set::{BlobMode, lock_blob};
    let env = Env::new().await?;
    let (fam, doc, _, ecg) = export_with_ecg(&env).await?;
    let alex = fam.profile("alex");
    let mut gate = env.tx().await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    lock_blob(&mut gate, alex, &ecg, BlobMode::Exclusive).await?;
    let (pool, blobs) = (env.db.pool.clone(), env.blobs.clone());
    let importing = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let summary = import_apple_health(&mut tx, &blobs, doc).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(summary)
    });
    wait_behind(&env.db.pool, gate_pid).await?;
    let held = export_row_locked(&env.db.pool, doc).await;
    gate.rollback().await?;
    let summary = importing.await??;
    assert!(
        !held?,
        "the import held the export row while it waited for its ECG's file lock"
    );
    assert_eq!(summary.reasons.get("not_assigned_or_retracted"), None, "{summary:?}");
    let ecgs: i64 = sqlx::query_scalar("select count(*) from document where profile_id = $1 and doc_type = 'ecg'")
        .bind(alex)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(ecgs, 1);
    Ok(())
}

/// The interleaving of an import and an upload of the export and its ECG (`lock_upload_profiles`) that
/// recheck 9 described cannot start: the import holds its profile `FOR NO KEY UPDATE` from its first
/// lock, and the upload's `FOR SHARE` on the same profile conflicts with it, so the upload waits at the
/// profile behind the import and takes no file lock first. Both then finish, without a deadlock.
#[tokio::test]
async fn apple_health_import_and_an_upload_of_its_files_meet_at_the_profile() -> R {
    use ownhealth_core::lock_set::{BlobMode, lock_blob};
    let env = Env::new().await?;
    let (fam, doc, export, ecg) = export_with_ecg(&env).await?;
    let alex = fam.profile("alex");
    // Hold the import on its ECG file lock, after it locked the profile.
    let mut gate = env.tx().await?;
    let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    lock_blob(&mut gate, alex, &ecg, BlobMode::Exclusive).await?;
    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let (pool, blobs) = (env.db.pool.clone(), env.blobs.clone());
    let importing = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        sqlx::query("set local deadlock_timeout = '10ms'")
            .execute(&mut *tx)
            .await?;
        let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let _ = pid_tx.send(pid);
        let summary = import_apple_health(&mut tx, &blobs, doc).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(summary)
    });
    let import_pid = pid_rx.await?;
    wait_behind(&env.db.pool, gate_pid).await?;
    let pool = env.db.pool.clone();
    let files = [ecg.clone(), export.clone()];
    let uploading = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        sqlx::query("set local deadlock_timeout = '10ms'")
            .execute(&mut *tx)
            .await?;
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let _ = ownhealth_core::review_locks::lock_upload_profiles(&mut tx, alex, &files).await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    });
    wait_behind(&env.db.pool, import_pid).await?;
    // The upload waits for the import, and has taken neither file: a third transaction can still take
    // the export's file lock exclusively.
    let mut probe = env.tx().await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *probe)
        .await?;
    let export_free = lock_blob(&mut probe, alex, &export, BlobMode::Exclusive).await.is_ok();
    probe.rollback().await?;
    assert!(
        export_free,
        "the upload took a file lock while it waited for the import"
    );
    gate.rollback().await?;
    let summary = importing.await??;
    uploading.await??;
    assert_eq!(summary.reasons.get("not_assigned_or_retracted"), None, "{summary:?}");
    Ok(())
}
