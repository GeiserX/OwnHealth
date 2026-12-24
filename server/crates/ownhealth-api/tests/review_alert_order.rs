//! Every page of the review list keeps its order with the ClinVar alerts read in one go (#602). All data is made up.

mod review_alerts;

use review_alerts::{R, env};
use serde_json::{Value, json};
use uuid::Uuid;

/// The order of a minor's list is that of the days it shows, on every page size. It follows the birth date and the
/// household's age of majority as they are at each request: without a birth date, of age, or with a lower age of
/// majority, the alerts stand where they are stored.
#[tokio::test]
async fn a_minor_s_list_keeps_its_order_on_every_page_size() -> R {
    let e = env().await?;
    let (stored, shown) = e.moved("lucia").await?;
    let filter = "&profile=lucia";
    e.every_page_size(filter, &shown, "a minor").await?;
    let others: Vec<Uuid> = shown.iter().copied().filter(|id| !stored.contains(id)).collect();
    let as_stored: Vec<Uuid> = stored.iter().copied().chain(others).collect();

    for (years, what) in [(None, "no birth date"), (Some(18), "of age for two days")] {
        e.born("lucia", years).await?;
        e.every_page_size(filter, &as_stored, what).await?;
    }
    e.born("lucia", Some(17)).await?;
    e.every_page_size(filter, &shown, "seventeen").await?;
    sqlx::query("insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', '16')")
        .bind(e.fam.household_id)
        .execute(&e.db.pool)
        .await?;
    e.every_page_size(filter, &as_stored, "a lower age of majority").await?;
    Ok(())
}

/// One list with the alerts of an adult and of a minor: each stands at the day it shows.
#[tokio::test]
async fn an_adult_and_a_minor_in_one_list_both_keep_their_order() -> R {
    let e = env().await?;
    let (_, shown) = e.moved("lucia").await?;
    let file = e.file("alex", "ADULT").await?;
    let mut expected = Vec::new();
    for (n, pair) in (0..).zip(shown.chunks(2)) {
        let day = f64::from(10 + n) + 0.25;
        let event = e.change(file, 100 + n, day, false).await?;
        expected.extend([pair[0], e.alert(event, day, false).await?, pair[1]]);
    }
    e.every_page_size("", &expected, "both").await
}

/// A person who came of age keeps an alert that tells of another change than its own: it stands at the day of that
/// change, under the file of that change, and counts there.
#[tokio::test]
async fn an_alert_of_a_person_who_came_of_age_stands_at_the_day_it_tells_of() -> R {
    let e = env().await?;
    let (first, second) = (e.file("lucia", "FIRST").await?, e.file("lucia", "SECOND").await?);
    // raised for the guardians of a child: the person reads the other change
    let own = e.change(first, 1, 1.0, false).await?;
    sqlx::query("insert into genome_event_reader (event_id, minor) values ($1, true)")
        .bind(own)
        .execute(&e.db.pool)
        .await?;
    e.change(second, 1, 12.0, false).await?;
    let moved = e.alert(own, 1.0, false).await?;
    let before = e.other_item("lucia", 5.0).await?;
    let plain = e.change(first, 2, 8.0, false).await?;
    let plain = e.alert(plain, 8.0, false).await?;
    let after = e.other_item("lucia", 15.0).await?;
    e.born("lucia", Some(18)).await?;

    let expected = [before, plain, moved, after];
    e.every_page_size("&profile=lucia", &expected, "of age").await?;
    for (file, alert) in [(first, plain), (second, moved)] {
        let filter = format!("&profile=lucia&document_id={file}");
        e.every_page_size(&filter, &[alert], "one file").await?;
    }
    let list = e.get("/api/review?status=open&profile=lucia").await?;
    assert_eq!(list["open_by_kind"]["genome_reinterpretation"], 2, "{list}");
    let files = e.get("/api/profiles/lucia/documents").await?;
    for file in [first, second] {
        let rows = files["items"].as_array().into_iter().flatten();
        let open: Vec<&Value> = rows
            .filter(|f| f["id"] == json!(file))
            .map(|f| &f["open_review"])
            .collect();
        assert_eq!(open, [&json!(1)], "open items of a file: {files}");
    }
    Ok(())
}
