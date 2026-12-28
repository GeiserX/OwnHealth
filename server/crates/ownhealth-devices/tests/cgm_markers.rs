//! Low and High marks of a sensor export and the 14-day summary. An export writes a reading outside
//! the sensor's range as a word, with no number. The summary counts the readings with a number, so it
//! has to say how many marks of the same days its figures leave out, and say so when it cannot know.
//! Synthetic exports for the Rivera family.

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{Env, R};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents;
use ownhealth_devices::{cgm, cgm_csv};
use ownhealth_ingest_structured::wearables;
use serde_json::{Value, json};
use uuid::Uuid;

const HEAD: &str = "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,\
    Source Device ID,Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
    Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n";

/// Glucose rows of 14 days at one every 15 minutes.
const ROWS: i64 = 14 * 96;

fn day0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).single().unwrap_or_default()
}

fn at(minutes: i64) -> DateTime<Utc> {
    day0() + Duration::minutes(minutes)
}

/// A Clarity export of one sensor with these glucose cells, its times written as they are (read as UTC).
fn clarity(rows: &[(DateTime<Utc>, String)]) -> Vec<u8> {
    let mut text = String::from(HEAD);
    for (i, (t, cell)) in rows.iter().enumerate() {
        text.push_str(&format!(
            "{},{},EGV,,,,iOS G7,{cell},,,,,{},8M4TQZ\n",
            i + 1,
            t.format("%Y-%m-%dT%H:%M:%S"),
            9_000_000 + 300 * i
        ));
    }
    text.into_bytes()
}

/// 14 days at one reading every 15 minutes, 110 mg/dL but for 96 rows `low` (03:00 to 04:45 on 12
/// nights) and 4 rows `high` (from 13:00 on the 14th day).
fn fortnight(low: &str, high: &str) -> Vec<(DateTime<Utc>, String)> {
    (0..ROWS)
        .map(|i| {
            let (day, slot) = (i / 96, i % 96);
            let cell = match (day, slot) {
                (0..=11, 12..20) => low,
                (13, 52..56) => high,
                _ => "110",
            };
            (at(i * 15), cell.to_string())
        })
        .collect()
}

/// Store the bytes as a document of `slug` and import it, its times read in `zone` (UTC without one).
async fn import(env: &Env, slug: &str, bytes: &[u8], zone: Option<&str>) -> anyhow::Result<(Uuid, Value, Value)> {
    let sha = env.blobs.put_bytes(BlobOwner::Profile(env.fam.profile(slug)), bytes)?;
    let mut c = env.db.pool.acquire().await?;
    let payload = json!({
        "profile_id": env.fam.profile(slug).to_string(),
        "household_id": env.fam.household_id.to_string(),
        "blob_sha256": sha,
        "filename": "clarity.csv",
    });
    let doc = ownhealth_ingest_structured::jobs::document_of_type(
        &mut c,
        &env.blobs,
        &payload,
        "text/csv",
        "upload",
        documents::WEARABLES_DOC_TYPE,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (summary, details) = cgm_csv::import_cgm_csv(&mut c, &env.blobs, doc, None, zone).await?;
    Ok((doc, summary.to_value(), details))
}

/// The summary of the 14 days before `end`, as the REST route writes it.
async fn summary_to(env: &Env, slug: &str, end: DateTime<Utc>) -> anyhow::Result<Value> {
    let mut c = env.db.pool.acquire().await?;
    let s = cgm::cgm_summary(&mut c, env.fam.profile(slug), end, 14).await?;
    Ok(serde_json::to_value(s)?)
}

async fn summary(env: &Env, slug: &str) -> anyhow::Result<Value> {
    summary_to(env, slug, at(ROWS * 15)).await
}

/// The same 14 days twice: once with the 100 readings outside the sensor's range as numbers, once as
/// marks. Without its marks the file reads as 0 % under range, and only the count of what was left out
/// tells the two apart.
#[tokio::test]
async fn a_summary_says_how_many_marks_its_figures_leave_out() -> R {
    let env = Env::new().await?;
    import(&env, "alex", &clarity(&fortnight("45", "320")), None).await?;
    let (_, result, _) = import(&env, "lucia", &clarity(&fortnight("Low", "High")), None).await?;
    assert_eq!(result["accepted"], json!(ROWS - 100), "{result}");

    let numbers = summary(&env, "alex").await?;
    assert_eq!(numbers["valid"], json!(true), "{numbers}");
    assert_eq!(numbers["readings"], json!(ROWS), "{numbers}");
    assert_eq!(numbers["wear_fraction"], json!(1.0), "{numbers}");
    assert_eq!(
        [
            &numbers["very_low_pct"],
            &numbers["in_range_pct"],
            &numbers["very_high_pct"]
        ],
        [&json!(7.1), &json!(92.6), &json!(0.3)],
        "{numbers}"
    );
    assert_eq!(numbers["mean_mg_dl"], json!(106.0), "{numbers}");

    // the figures and the wear are those of the readings with a number, and stay so
    let marks = summary(&env, "lucia").await?;
    assert_eq!(marks["valid"], json!(true), "{marks}");
    assert_eq!(marks["readings"], json!(ROWS - 100), "{marks}");
    assert_eq!(marks["wear_fraction"], json!(0.926), "{marks}");
    assert_eq!(
        [&marks["very_low_pct"], &marks["in_range_pct"], &marks["very_high_pct"]],
        [&json!(0.0), &json!(100.0), &json!(0.0)],
        "{marks}"
    );
    assert_eq!(marks["mean_mg_dl"], json!(110.0), "{marks}");
    // so the answer has to say what they leave out
    assert_eq!(
        marks["outside_range"],
        json!({"below": 96, "above": 4, "exports_not_counted": 0}),
        "{marks}"
    );
    assert_eq!(
        numbers["outside_range"],
        json!({"below": 0, "above": 0, "exports_not_counted": 0}),
        "{numbers}"
    );
    Ok(())
}

fn row(minutes: i64, cell: &str) -> (DateTime<Utc>, String) {
    (at(minutes), cell.to_string())
}

fn outside(below: Value, above: Value, exports_not_counted: i64) -> Value {
    json!({"below": below, "above": above, "exports_not_counted": exports_not_counted})
}

/// The marks a document holds: (time, side), in time order.
async fn marks(env: &Env, doc: Uuid) -> anyhow::Result<Vec<(DateTime<Utc>, String)>> {
    Ok(
        sqlx::query_as("select t, side from cgm_marker where document_id = $1 order by t")
            .bind(doc)
            .fetch_all(&env.db.pool)
            .await?,
    )
}

/// Withdraw a document as the route does: its status, then its facts.
async fn withdraw(env: &Env, doc: Uuid) -> R {
    let mut c = env.db.pool.acquire().await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, doc, "wrong file").await?;
    Ok(())
}

/// Leave a document as an import before marks were kept left it: none stored, and no word about them.
async fn as_imported_before(env: &Env, doc: Uuid) -> R {
    sqlx::query("delete from cgm_marker where document_id = $1")
        .bind(doc)
        .execute(&env.db.pool)
        .await?;
    let changed = sqlx::query("update document set flags = flags #- '{cgm_csv,markers}' where id = $1")
        .bind(doc)
        .execute(&env.db.pool)
        .await?;
    assert_eq!(changed.rows_affected(), 1);
    Ok(())
}

/// Every glucose row of a file is imported or counted under one reason, marks included, whether or not
/// their time reads, on the first import and on the next.
#[tokio::test]
async fn every_glucose_row_is_imported_or_counted_once() -> R {
    let env = Env::new().await?;
    let mut rows: Vec<_> = (0..10).map(|i| row(i * 15, "110")).collect();
    // a repeated time, three marks, a cell that is no reading
    rows.extend([
        row(0, "111"),
        row(150, "Low"),
        row(165, "Low"),
        row(180, "High"),
        row(195, "n/a"),
    ]);
    let mut bytes = clarity(&rows);
    // a reading and a mark whose time does not read, and an event that is no glucose row
    bytes.extend_from_slice(b"16,sometime,EGV,,,,iOS G7,110,,,,,1,8M4TQZ\n");
    bytes.extend_from_slice(b"17,sometime,EGV,,,,iOS G7,Low,,,,,1,8M4TQZ\n");
    bytes.extend_from_slice(b"18,2026-03-01T09:00:00,Insulin,,,,iOS G7,,2,,,,1,8M4TQZ\n");
    let glucose_rows = rows.len() as i64 + 2;

    let (doc, first, details) = import(&env, "alex", &bytes, None).await?;
    let (_, second, _) = import(&env, "alex", &bytes, None).await?;
    for summary in [&first, &second] {
        let reasons: i64 = summary["reasons"]
            .as_object()
            .map(|r| r.values().filter_map(Value::as_i64).sum())
            .unwrap_or_default();
        assert_eq!(summary["skipped"], json!(reasons), "{summary}");
        assert_eq!(
            summary["accepted"].as_i64().unwrap_or_default() + reasons,
            glucose_rows,
            "{summary}"
        );
        assert_eq!(summary["reasons"]["below_sensor_range"], json!(3), "{summary}");
        assert_eq!(summary["reasons"]["above_sensor_range"], json!(1), "{summary}");
    }
    assert_eq!(first["accepted"], json!(10), "{first}");
    assert_eq!(second["accepted"], json!(0), "{second}");
    assert_eq!(second["reasons"]["duplicate"], json!(10), "{second}");
    // the stored marks and the one without a time are the marks counted above
    assert_eq!(details["markers"], json!({"below": 2, "above": 1, "untimed": 1}));
    assert_eq!(
        marks(&env, doc).await?,
        [
            (at(150), "below".to_string()),
            (at(165), "below".to_string()),
            (at(180), "above".to_string())
        ]
    );
    // a mark is no reading: nothing with a number was stored for it
    let numbers: i64 = sqlx::query_scalar("select count(*) from wearable_sample where document_id = $1")
        .bind(doc)
        .fetch_one(&env.db.pool)
        .await?;
    assert_eq!(numbers, 10);
    Ok(())
}

/// Two exports of one sensor that hold the same marks count each once, and withdrawing one takes no
/// mark the other holds.
#[tokio::test]
async fn overlapping_exports_count_a_mark_once_and_each_keeps_its_own() -> R {
    let env = Env::new().await?;
    let rows = fortnight("Low", "High");
    let (longer, ..) = import(&env, "lucia", &clarity(&rows), None).await?;
    // the first seven days again, in a file of their own: 7 nights of 8 Low rows
    let (week, ..) = import(&env, "lucia", &clarity(&rows[..7 * 96]), None).await?;
    assert_eq!(
        (marks(&env, longer).await?.len(), marks(&env, week).await?.len()),
        (100, 56)
    );
    assert_eq!(
        summary(&env, "lucia").await?["outside_range"],
        outside(json!(96), json!(4), 0)
    );

    withdraw(&env, longer).await?;
    assert!(marks(&env, longer).await?.is_empty());
    assert_eq!(
        summary(&env, "lucia").await?["outside_range"],
        outside(json!(56), json!(0), 0)
    );
    withdraw(&env, week).await?;
    assert_eq!(
        summary(&env, "lucia").await?["outside_range"],
        outside(json!(0), json!(0), 0)
    );
    Ok(())
}

/// The window takes the marks from its first instant up to its end, as it takes the readings.
#[tokio::test]
async fn a_window_counts_the_marks_that_lie_in_it() -> R {
    let env = Env::new().await?;
    import(
        &env,
        "alex",
        &clarity(&[row(0, "Low"), row(15, "High"), row(30, "110")]),
        None,
    )
    .await?;
    let fortnight = Duration::days(14);
    for (end, below, above) in [
        (at(0), 0, 0),
        (at(15), 1, 0),
        (at(16), 1, 1),
        (at(0) + fortnight, 1, 1),
        (at(1) + fortnight, 0, 1),
        (at(16) + fortnight, 0, 0),
    ] {
        assert_eq!(
            summary_to(&env, "alex", end).await?["outside_range"],
            outside(json!(below), json!(above), 0),
            "the 14 days to {end}"
        );
    }
    Ok(())
}

/// The same file read again in another zone moves its marks with its readings and leaves none behind.
#[tokio::test]
async fn a_file_read_in_another_zone_moves_its_marks() -> R {
    let env = Env::new().await?;
    let bytes = clarity(&[row(600, "110"), row(615, "Low"), row(630, "High")]);
    let (doc, ..) = import(&env, "alex", &bytes, None).await?;
    let (again, _, details) = import(&env, "alex", &bytes, Some("Europe/Madrid")).await?;
    assert_eq!(again, doc);
    assert_eq!(details["replaced"], json!(1), "{details}");
    // Madrid is one hour ahead of UTC in the first days of March
    assert_eq!(
        marks(&env, doc).await?,
        [(at(555), "below".to_string()), (at(570), "above".to_string())]
    );
    Ok(())
}

/// A file imported before marks were kept: the summary does not know how many it leaves out and says
/// so, never 0. The same file uploaded again is counted.
#[tokio::test]
async fn a_file_from_before_marks_were_kept_is_not_known_until_it_is_read_again() -> R {
    let env = Env::new().await?;
    let bytes = clarity(&fortnight("Low", "High"));
    let (doc, ..) = import(&env, "alex", &bytes, None).await?;
    as_imported_before(&env, doc).await?;
    let before = summary(&env, "alex").await?;
    assert_eq!(before["readings"], json!(ROWS - 100), "{before}");
    assert_eq!(
        before["outside_range"],
        outside(Value::Null, Value::Null, 1),
        "{before}"
    );

    let (again, result, _) = import(&env, "alex", &bytes, None).await?;
    assert_eq!((again, &result["accepted"]), (doc, &json!(0)), "{result}");
    assert_eq!(
        summary(&env, "alex").await?["outside_range"],
        outside(json!(96), json!(4), 0)
    );

    // a file that was stored before the window starts holds nothing of it
    as_imported_before(&env, doc).await?;
    sqlx::query("update document set created_at = $2 where id = $1")
        .bind(doc)
        .bind(day0() - Duration::days(2))
        .execute(&env.db.pool)
        .await?;
    assert_eq!(
        summary(&env, "alex").await?["outside_range"],
        outside(json!(0), json!(0), 0)
    );
    Ok(())
}

/// Beside a file nobody counted, a count is the least there are: it is given when there is one, and a
/// count of none is not known.
#[tokio::test]
async fn a_count_beside_an_uncounted_file_is_never_given_as_none() -> R {
    let env = Env::new().await?;
    import(&env, "alex", &clarity(&fortnight("Low", "110")), None).await?;
    let (old, ..) = import(&env, "alex", &clarity(&[row(ROWS * 15 + 5, "110")]), None).await?;
    as_imported_before(&env, old).await?;
    assert_eq!(
        summary(&env, "alex").await?["outside_range"],
        outside(json!(96), Value::Null, 1)
    );
    // another profile's answer does not change with it
    assert_eq!(
        summary(&env, "lucia").await?["outside_range"],
        outside(json!(0), json!(0), 0)
    );
    Ok(())
}

/// One glucose row of `sensor` in a Clarity export.
fn line(t: DateTime<Utc>, sensor: &str, cell: &str) -> String {
    let t = t.format("%Y-%m-%dT%H:%M:%S");
    format!("1,{t},EGV,,,,{sensor},{cell},,,,,1,8M4TQZ\n")
}

/// A Clarity export of these rows.
fn export(rows: &str) -> Vec<u8> {
    format!("{HEAD}{rows}").into_bytes()
}

/// The rows `slots` of the 14 days, every 15 minutes, in which the first sensor reads 110 and the second 220.
fn pair(slots: std::ops::Range<i64>, first: &str, second: &str) -> String {
    slots
        .flat_map(|i| [line(at(i * 15), first, "110"), line(at(i * 15), second, "220")])
        .collect()
}

/// `with` is `without` but for the count of marks and the ids of the sources.
fn same_figures(without: &Value, mut with: Value) {
    for key in ["outside_range", "sources"] {
        with[key] = without[key].clone();
    }
    assert_eq!(&with, without);
}

/// The sensors of a profile that have a source, in the order they got it.
async fn sources(env: &Env, slug: &str) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("select external_id from wearable_source where profile_id = $1 order by id")
            .bind(env.fam.profile(slug))
            .fetch_all(&env.db.pool)
            .await?,
    )
}

/// A file that only has marks of sensor B, then one in which A and B read at the same times, A first. A sensor
/// takes its place with its first number, so the figures are A's, as without the first file.
#[tokio::test]
async fn marks_of_an_earlier_file_give_a_sensor_no_place() -> R {
    let env = Env::new().await?;
    let marks = line(at(5), "Sensor B", "Low") + &line(at(20), "Sensor B", "High");
    let numbers = export(&pair(0..ROWS, "Sensor A", "Sensor B"));
    import(&env, "lucia", &export(&marks), None).await?;
    let only_marks = summary(&env, "lucia").await?;
    assert_eq!(only_marks["readings"], json!(0), "{only_marks}");
    assert_eq!(
        only_marks["outside_range"],
        outside(json!(1), json!(1), 0),
        "{only_marks}"
    );
    assert_eq!(sources(&env, "lucia").await?, Vec::<String>::new());

    import(&env, "alex", &numbers, None).await?;
    import(&env, "lucia", &numbers, None).await?;
    assert_eq!(sources(&env, "lucia").await?, ["Sensor A", "Sensor B"]);
    let without = summary(&env, "alex").await?;
    let with = summary(&env, "lucia").await?;
    assert_eq!(without["mean_mg_dl"], json!(110.0), "{without}");
    assert_eq!(with["outside_range"], outside(json!(1), json!(1), 0), "{with}");
    same_figures(&without, with);
    Ok(())
}

/// A file that only has marks of sensor C between two files with numbers: A's on the first day, then B's and C's
/// at the same times, B first.
#[tokio::test]
async fn marks_between_two_files_with_numbers_change_no_figure() -> R {
    let env = Env::new().await?;
    let first: String = (0..96).map(|i| line(at(i * 15), "Sensor A", "110")).collect();
    let second = export(&pair(96..ROWS, "Sensor B", "Sensor C"));
    for slug in ["alex", "lucia"] {
        import(&env, slug, &export(&first), None).await?;
        if slug == "lucia" {
            import(&env, slug, &export(&line(at(5), "Sensor C", "Low")), None).await?;
        }
        import(&env, slug, &second, None).await?;
        assert_eq!(sources(&env, slug).await?, ["Sensor A", "Sensor B", "Sensor C"]);
    }
    let without = summary(&env, "alex").await?;
    let with = summary(&env, "lucia").await?;
    assert_eq!(without["mean_mg_dl"], json!(110.0), "{without}");
    assert_eq!(with["outside_range"], outside(json!(1), json!(0), 0), "{with}");
    same_figures(&without, with);
    Ok(())
}

/// The order a person set stays as it is, whatever marks come before or after it.
#[tokio::test]
async fn marks_leave_the_order_a_person_set() -> R {
    let env = Env::new().await?;
    let pid = env.fam.profile("alex");
    import(&env, "alex", &export(&line(at(5), "Sensor B", "Low")), None).await?;
    import(&env, "alex", &export(&pair(0..ROWS, "Sensor A", "Sensor B")), None).await?;
    assert_eq!(summary(&env, "alex").await?["mean_mg_dl"], json!(110.0));
    let mut c = env.db.pool.acquire().await?;
    let b: i16 =
        sqlx::query_scalar("select id from wearable_source where profile_id = $1 and external_id = 'Sensor B'")
            .bind(pid)
            .fetch_one(&mut *c)
            .await?;
    wearables::set_priority(&mut c, pid, cgm::METRIC, &[b]).await?;
    let set = summary(&env, "alex").await?;
    assert_eq!(set["mean_mg_dl"], json!(220.0), "{set}");

    let later = line(at(35), "Sensor A", "High") + &line(at(35), "Sensor B", "Low");
    import(&env, "alex", &export(&later), None).await?;
    let mut after = summary(&env, "alex").await?;
    assert_eq!(after["outside_range"], outside(json!(2), json!(1), 0), "{after}");
    after["outside_range"] = set["outside_range"].clone();
    assert_eq!(after, set);
    assert_eq!(wearables::priority(&mut c, pid, cgm::METRIC).await?.first(), Some(&b));
    assert_eq!(sources(&env, "alex").await?, ["Sensor A", "Sensor B"]);
    Ok(())
}

/// Two sensors that read at the same times, 110 and 220. The summary counts one of them, the one whose row
/// with a number comes first, and a Low row before it moves no figure to the other sensor. A sensor that
/// only has marks comes after both.
#[tokio::test]
async fn a_leading_mark_changes_no_figure_of_two_sensors() -> R {
    let env = Env::new().await?;
    let numbers = pair(0..ROWS, "Sensor A", "Sensor B");
    let marks = line(at(5), "Sensor C", "High") + &line(at(5), "Sensor B", "Low");
    let (.., plain) = import(&env, "alex", &export(&numbers), None).await?;
    let (.., marked) = import(&env, "lucia", &export(&(marks + &numbers)), None).await?;
    assert_eq!(plain["devices"], json!(["Sensor A", "Sensor B"]), "{plain}");
    assert_eq!(
        marked["devices"],
        json!(["Sensor A", "Sensor B", "Sensor C"]),
        "{marked}"
    );

    let without = summary(&env, "alex").await?;
    let with = summary(&env, "lucia").await?;
    assert_eq!(without["mean_mg_dl"], json!(110.0), "{without}");
    assert_eq!(with["outside_range"], outside(json!(1), json!(1), 0), "{with}");
    same_figures(&without, with);
    // a sensor that only has marks gets no source
    assert_eq!(sources(&env, "lucia").await?, ["Sensor A", "Sensor B"]);
    Ok(())
}

/// Deleting a profile deletes its marks, and only those.
#[tokio::test]
async fn deleting_a_profile_deletes_its_marks() -> R {
    let env = Env::new().await?;
    let bytes = clarity(&[row(0, "110"), row(15, "Low")]);
    import(&env, "alex", &bytes, None).await?;
    import(&env, "lucia", &bytes, None).await?;
    let mut tx = env.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, env.fam.profile("lucia")).await?;
    tx.commit().await?;
    let left: Vec<Uuid> = sqlx::query_scalar("select profile_id from cgm_marker")
        .fetch_all(&env.db.pool)
        .await?;
    assert_eq!(left, [env.fam.profile("alex")]);
    Ok(())
}
