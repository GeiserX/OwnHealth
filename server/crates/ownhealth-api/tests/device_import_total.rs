//! What a device import tells a reader who may not open every file of the household (issue 682): how many readings the
//! file has and what is about the file itself, never how many were already in an earlier file. One import of each kind.
//! Synthetic files only.

#[path = "../../ownhealth-devices/tests/fit_writer/mod.rs"]
mod fit_writer;
mod lane_i;

use fit_writer as fw;
use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::access::{all_scopes, set_grant};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Each device import: its job, the key of its details, and those details that are about other files too.
const KINDS: [(&str, &str, &[&str]); 6] = [
    ("import.fit", "fit", &["heart_rate_minutes", "distances", "energy"]),
    (
        "import.cgm_csv",
        "cgm_csv",
        &[
            "readings",
            "duplicates",
            "held",
            "again",
            "replaced",
            "replaced_timezone",
        ],
    ),
    ("import.gadgetbridge", "gadgetbridge", &["samples", "duplicates"]),
    ("import.garmin_zip", "garmin", ARCHIVE),
    ("import.strava_zip", "strava", ARCHIVE),
    ("import.fitbit_takeout", "fitbit_takeout", ARCHIVE),
];
const ARCHIVE: &[&str] = &["archive_sha256", "latest", "legacy_unreadable", "uploaded"];

/// A run with a heart rate in each of its `minutes`.
fn run(minutes: i64) -> Vec<u8> {
    let mut w = fw::Writer::default();
    fw::file_id(&mut w, 4, fw::SERIAL, fw::WATCH, fw::RUN_START);
    w.define(1, fw::RECORD, &[(253, 4, fw::UINT32), (3, 1, fw::UINT8)]);
    for minute in 0..minutes {
        let at = fw::fit_time(fw::RUN_START + 60 * minute);
        w.data(1, &[fw::V::U32(at), fw::V::U8(120)]);
    }
    w.finish()
}

/// A Dexcom Clarity export with a reading each five minutes.
fn clarity(readings: u32) -> Vec<u8> {
    let mut csv = String::from(
        "Index,Timestamp (YYYY-MM-DDThh:mm:ss),Event Type,Event Subtype,Patient Info,Device Info,Source Device ID,\
         Glucose Value (mg/dL),Insulin Value (u),Carb Value (grams),Duration (hh:mm:ss),\
         Glucose Rate of Change (mg/dL/min),Transmitter Time (Long Integer),Transmitter ID\n",
    );
    for n in 0..readings {
        let (minute, ticks) = (5 * n, 3_456_000 + 300 * n);
        csv += &format!("{n},2026-11-14T20:{minute:02}:17,EGV,,,,iOS G7,120,,,,,{ticks},7Q2RLX\n");
    }
    csv.into_bytes()
}

/// A Gadgetbridge database of one band: a resting heart rate each day from the day `from` on, one for each entry of
/// `people`, who it is of.
fn gadgetbridge(from: i64, people: &[i64]) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("Gadgetbridge");
    let db = rusqlite::Connection::open(&file)?;
    db.execute_batch(
        "create table DEVICE (_id integer primary key, NAME text not null, IDENTIFIER text not null unique);
         insert into DEVICE values (1, 'Amazfit Band 7', 'C8:0F:10:00:00:01');
         create table HUAMI_HEART_RATE_RESTING_SAMPLE (TIMESTAMP integer not null, DEVICE_ID integer not null,
           USER_ID integer not null, HEART_RATE integer not null, primary key (TIMESTAMP, DEVICE_ID));",
    )?;
    for (day, person) in (from..).zip(people) {
        db.execute(
            "insert into HUAMI_HEART_RATE_RESTING_SAMPLE values (?1, 1, ?2, 54)",
            (1_793_000_000_000 + 86_400_000 * day, person),
        )?;
    }
    drop(db);
    Ok(std::fs::read(&file)?)
}

/// The same export made once more: the files in it are the same, and a comment at its end makes it another archive.
fn made_again(archive: &[u8]) -> Vec<u8> {
    let comment = b"made again";
    let files = archive.strip_suffix(&[0, 0]).expect("an archive without a comment");
    [files, &[comment.len() as u8, 0], comment].concat()
}

/// An export of `kind`, and a later one that holds the same readings (and more, where the file is made here). The later
/// Gadgetbridge database no longer has the first day of the earlier one.
fn exports(kind: &str) -> anyhow::Result<(&'static str, Vec<u8>, Vec<u8>)> {
    let archive = |bytes: &[u8]| anyhow::Ok(("export.zip", bytes.to_vec(), made_again(bytes)));
    Ok(match kind {
        "import.fit" => ("run.fit", run(3), run(5)),
        "import.cgm_csv" => ("clarity.csv", clarity(3), clarity(5)),
        "import.gadgetbridge" => ("Gadgetbridge.db", gadgetbridge(0, &[1; 3])?, gadgetbridge(1, &[1; 4])?),
        "import.garmin_zip" => archive(include_bytes!("../../../../fixtures/garmin/lucia-history.zip"))?,
        "import.strava_zip" => archive(include_bytes!("../../../../fixtures/strava/lucia-history.zip"))?,
        "import.fitbit_takeout" => archive(include_bytes!("../../../../fixtures/fitbit/legacy.zip"))?,
        other => anyhow::bail!("{other}: no export for it here"),
    })
}

async fn run_imports(a: &App, kind: &str) -> R {
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 50, Some(&[kind.to_string()])).await?;
    Ok(())
}

/// Alex's upload of `bytes` to the own profile, imported: its job and its document.
async fn import(a: &App, kind: &str, name: &str, bytes: &[u8]) -> anyhow::Result<(i64, Uuid)> {
    let (s, v) = a.upload("alex", &[("profile", "alex")], &[(name, bytes)]).await?;
    assert_eq!(s, StatusCode::OK, "{kind}: {v}");
    let job = v["items"][0]["job_id"].as_i64().expect("job");
    run_imports(a, kind).await?;
    let (state, document): (String, Option<Uuid>) =
        sqlx::query_as("select state, (result->>'document_id')::uuid from job where id = $1 and kind = $2")
            .bind(job)
            .bind(kind)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(state, "done", "{kind}");
    Ok((job, document.expect("document")))
}

/// What the database holds of an import: the result of its job and the flags of its document.
async fn stored(a: &App, (job, document): (i64, Uuid)) -> anyhow::Result<(Value, Value)> {
    Ok(
        sqlx::query_as("select j.result, d.flags from job j, document d where j.id = $1 and d.id = $2")
            .bind(job)
            .bind(document)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// The job, the document and its row in the list, as Alex reads them.
async fn told(a: &App, (job, document): (i64, Uuid)) -> anyhow::Result<[Value; 3]> {
    let (s, jobs) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    let (s, one) = a.get("alex", &format!("/documents/{document}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    let (s, list) = a.get("alex", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let mut rows = list["items"].as_array().into_iter().flatten();
    let row = rows.find(|d| d["id"] == json!(document)).expect("the row");
    Ok([jobs["jobs"][0].clone(), one, row.clone()])
}

/// The same without the ids and the times, which differ from one import to the next, and without the texts that are
/// marked as untrusted with a token of their own.
fn without_ids_and_times(answers: [Value; 3]) -> [Value; 3] {
    let [mut job, one, row] = answers;
    for key in ["id", "document_id", "profile_id", "created_at", "finished_at"] {
        job.as_object_mut().expect("a job").shift_remove(key);
    }
    job["result"]
        .as_object_mut()
        .expect("a result")
        .shift_remove("document_id");
    let document = |answer: Value| {
        let mut flags = answer["flags"].clone();
        // `flags["import"]` would add the key to a document that has no summary
        if let Some(import) = flags.get_mut("import").and_then(Value::as_object_mut) {
            import.shift_remove("document_id");
        }
        json!({
            "flags": flags,
            "doc_type": answer["doc_type"],
            "status": answer["status"],
            "collected_at": answer["collected_at"],
            "open_review": answer["open_review"],
            "reading": answer["reading"],
        })
    };
    [job, document(one), document(row)]
}

/// Whether Alex may open every file of the household with their own rights, or has the family's own grants.
async fn alex_opens_every_file(a: &App, all: bool) -> R {
    let every = all_scopes();
    let mut conn = a.conn().await?;
    for (slug, role) in [("sam", "viewer"), ("carmen", "caregiver")] {
        let scopes = all.then_some(&every);
        set_grant(
            &mut conn,
            a.family.user("alex"),
            a.family.profile(slug),
            role,
            scopes,
            None,
            None,
        )
        .await?;
    }
    Ok(())
}

/// What the later export tells Alex, while the earlier one is on the profile and after it left to a profile that Alex
/// may not open. `earlier` false: the later export is the only one there ever was.
/// When readings leave with the earlier one, the move makes OwnHealth read the later export again, a FIT file excepted.
/// While that reading waits, the document and its row say `queued`, have no summary, and change in nothing else. An
/// account export takes over every reading that both files hold, so nothing leaves with the earlier one here, and
/// nothing changes.
async fn told_of_the_later_export(kind: &str, earlier: bool) -> anyhow::Result<([[Value; 3]; 2], Value)> {
    let a = app().await?;
    let (name, first, second) = exports(kind)?;
    let moved = if earlier {
        Some(import(&a, kind, name, &first).await?.1)
    } else {
        None
    };
    let later = import(&a, kind, name, &second).await?;
    let held = stored(&a, later).await?;
    let before = without_ids_and_times(told(&a, later).await?);
    assert_eq!(
        stored(&a, later).await?,
        held,
        "{kind}: reading it changed what is stored"
    );
    if let Some(document) = moved {
        // what leaves with the earlier file: the readings it still owns, and the documents it brought in
        let leaves: i64 = sqlx::query_scalar(
            "select (select count(*) from wearable_sample where document_id = $1) \
             + (select count(*) from document where flags->>'parent_document' = $1::text and status = 'active')",
        )
        .bind(document)
        .fetch_one(&a.rt.pool)
        .await?;
        if ["import.cgm_csv", "import.gadgetbridge"].contains(&kind) {
            assert!(leaves > 0, "{kind}: nothing leaves with the earlier file");
        }
        let to = Some(json!({"profile": "lucia"}));
        let (s, v) = a.post("alex", &format!("/documents/{document}/assign"), to).await?;
        assert_eq!(s, StatusCode::OK, "{kind}: {v}");
        let waiting = without_ids_and_times(told(&a, later).await?);
        let mut owed = before.clone();
        if kind != "import.fit" && leaves > 0 {
            for file in &mut owed[1..] {
                file["reading"] = json!("queued");
                file["flags"].as_object_mut().expect("flags").shift_remove("import");
            }
        }
        assert_eq!(waiting, owed, "{kind}: after the move, before the second reading");
        run_imports(&a, kind).await?;
    }
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    let after = without_ids_and_times(told(&a, later).await?);
    Ok(([before, after], held.0))
}

/// An import reads the same with an earlier file as without one, before that file leaves the profile and after.
async fn tells_of_no_earlier_file(kind: &str) -> R {
    ownhealth_devices::register();
    let (with, met) = told_of_the_later_export(kind, true).await?;
    let (without, fresh) = told_of_the_later_export(kind, false).await?;
    // positive control: the earlier file is in the stored counts
    let count = |result: &Value, name: &str| result[name].as_i64().unwrap_or_default();
    assert!(count(&met["reasons"], "duplicate") > 0, "{kind}: {met}");
    assert!(
        count(&met, "accepted") < count(&fresh, "accepted"),
        "{kind}: {met} {fresh}"
    );
    let (_, key, left_out) = KINDS.into_iter().find(|(job, ..)| *job == kind).expect("a kind");
    let total: i64 = ["accepted", "queued", "skipped"]
        .iter()
        .map(|name| count(&fresh, name))
        .sum();
    let places = ["the job", "the document", "the document list"];
    for (when, (with, without)) in ["before the move", "after the move"]
        .into_iter()
        .zip(with.iter().zip(&without))
    {
        for (place, (with, without)) in places.into_iter().zip(with.iter().zip(without)) {
            assert_eq!(with, without, "{kind}: {place}, {when}");
            let (import, details) = match place {
                "the job" => (&with["result"], &with["result"][key]),
                _ => (&with["flags"]["import"], &with["flags"][key]),
            };
            assert_eq!(import["total"], json!(total), "{kind}: {place}, {when}: {with}");
            if (kind, place) == ("import.gadgetbridge", "the job") {
                // the result of this job has the counts alone: only the document holds the details
                assert_eq!(*details, Value::Null, "{kind}: {place}, {when}: {with}");
                continue;
            }
            let details = details.as_object().expect("details");
            assert!(!details.is_empty(), "{kind}: {place}, {when}: {with}");
            for name in left_out {
                assert!(!details.contains_key(*name), "{kind}: {place}, {when}: {name}: {with}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn i682_a_fit_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.fit").await
}

#[tokio::test]
async fn i682_a_cgm_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.cgm_csv").await
}

#[tokio::test]
async fn i682_a_gadgetbridge_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.gadgetbridge").await
}

#[tokio::test]
async fn i682_a_garmin_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.garmin_zip").await
}

#[tokio::test]
async fn i682_a_strava_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.strava_zip").await
}

#[tokio::test]
async fn i682_a_fitbit_import_tells_of_no_earlier_file() -> R {
    tells_of_no_earlier_file("import.fitbit_takeout").await
}

/// Who may open every file of the household reads what is stored, as it is stored. Only the digest of an activity
/// export stays out of the job (#633).
#[tokio::test]
async fn i682_who_opens_every_file_reads_what_is_stored() -> R {
    ownhealth_devices::register();
    for (kind, key, left_out) in KINDS {
        let a = app().await?;
        let (name, first, second) = exports(kind)?;
        import(&a, kind, name, &first).await?;
        let later = import(&a, kind, name, &second).await?;
        alex_opens_every_file(&a, true).await?;
        let (mut result, flags) = stored(&a, later).await?;
        if left_out.contains(&"archive_sha256") {
            let digest = result[key]
                .as_object_mut()
                .and_then(|d| d.shift_remove("archive_sha256"));
            assert!(digest.is_some_and(|digest| digest.is_string()), "{kind}: {result}");
        }
        let [job, one, row] = told(&a, later).await?;
        assert_eq!(job["result"], result, "{kind}");
        for (place, answer) in [("the document", &one), ("the document list", &row)] {
            for part in ["import", key] {
                assert_eq!(answer["flags"][part], flags[part], "{kind}: {place}: {part}");
            }
        }
        alex_opens_every_file(&a, false).await?;
        assert_ne!(told(&a, later).await?[0]["result"], result, "{kind}: the control");
    }
    Ok(())
}

/// A database of several people brings nothing, and says why to every reader of the profile's wearables.
#[tokio::test]
async fn i682_a_database_of_several_people_still_says_so() -> R {
    ownhealth_devices::register();
    let a = app().await?;
    let kind = "import.gadgetbridge";
    let later = import(&a, kind, "Gadgetbridge.db", &gadgetbridge(0, &[1, 1, 2])?).await?;
    let [job, one, row] = without_ids_and_times(told(&a, later).await?);
    let told = json!({"total": 3, "reasons": {"several_people": 3}});
    assert_eq!(job["result"], told);
    assert_eq!((&one["flags"]["import"], &row["flags"]["import"]), (&told, &told));
    Ok(())
}

/// A Garmin, Strava or Fitbit export without a reading is answered without `queued`. It still has its total, and its
/// list of the files that were left out.
#[tokio::test]
async fn i682_an_export_without_a_reading_tells_its_total_and_its_files() -> R {
    let a = app().await?;
    for (kind, key) in [
        ("import.garmin_zip", "garmin"),
        ("import.strava_zip", "strava"),
        ("import.fitbit_takeout", "fitbit_takeout"),
    ] {
        let details = json!({"files_imported": 0, "not_imported": [{"member": "a.json", "reason": "no_readings"}]});
        let result = Map::from_iter([
            ("accepted".to_string(), json!(0)),
            ("skipped".to_string(), json!(0)),
            ("reasons".to_string(), json!({})),
            (key.to_string(), details.clone()),
        ]);
        let job: i64 = sqlx::query_scalar(
            "insert into job (kind, state, payload, result) values ($1, 'dead', $2, $3) returning id",
        )
        .bind(kind)
        .bind(json!({"profile_id": a.family.profile("alex"), "filename": "export.zip"}))
        .bind(Value::Object(result))
        .fetch_one(&a.rt.pool)
        .await?;
        let (s, v) = a.get("alex", &format!("/jobs?ids={job}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            v["jobs"][0]["result"],
            json!({"total": 0, "reasons": {}, key: details}),
            "{kind}"
        );
    }
    Ok(())
}
