//! A record that a later version marks as sensitive, read in the browser by a person who may read the records of the
//! profile and not the sensitive ones. All data is made up.

#[path = "auth_support.rs"]
mod support;

use serde_json::{Value, json};
use support::{Client, Env};

type R = anyhow::Result<()>;

const PLAIN: [&str; 2] = ["read:summary", "read:records"];
const SENSITIVE: [&str; 3] = ["read:summary", "read:records", "read:sensitive"];

async fn grant_sam(env: &Env, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'viewer', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(env.user("sam"))
        .bind(env.profile("alex"))
        .bind(categories)
        .execute(env.pool())
        .await?;
    Ok(())
}

async fn write(who: &mut Client, path: &str, body: Value) -> anyhow::Result<String> {
    let r = who.post(path, &body).await?;
    assert_eq!(r.status, 201, "{path}: {:?}", r.json);
    Ok(r.json["id"].as_str().unwrap_or_default().to_string())
}

/// The first version has no label, the second one has it. The answers in which Sam still reads the first.
async fn leaks(kind: &str, first: Value, second: Value, text: &str) -> anyhow::Result<Vec<String>> {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let base = format!("/api/profiles/alex/records/{kind}");
    let old = write(&mut alex, &base, first).await?;
    write(&mut alex, &format!("{base}/{old}/correct"), second).await?;
    let mut sam = env.as_user(env.user("sam")).await?;
    let paths = [format!("{base}?history=true"), format!("{base}/{old}")];
    grant_sam(&env, &SENSITIVE).await?;
    for path in &paths {
        let r = sam.get(path).await?;
        assert_eq!(r.status, 200, "{path}, with read:sensitive: {:?}", r.json);
        assert!(r.json.to_string().contains(text), "{path}: {:?}", r.json);
    }
    grant_sam(&env, &PLAIN).await?;
    let r = sam.get(&base).await?;
    assert_eq!(r.status, 200, "{:?}", r.json);
    assert!(
        !r.json.to_string().contains(text),
        "the labelled version of now: {:?}",
        r.json
    );
    let mut found = Vec::new();
    for path in paths {
        let r = sam.get(&path).await?;
        if r.json.to_string().contains(text) {
            found.push(path);
        }
    }
    Ok(found)
}

#[tokio::test]
async fn the_browser_hides_the_earlier_version_of_a_medicine_labelled_later() -> R {
    let text = "Quixomab 5 mg";
    let body = |labels: Value| json!({"name": text, "started": "2026-05-02", "sensitivity": labels});
    let found = leaks("medication", body(json!([])), body(json!(["mental_health"])), text).await?;
    assert!(
        found.is_empty(),
        "a reader without read:sensitive reads it in: {found:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn the_browser_hides_the_earlier_version_of_a_condition_labelled_later() -> R {
    let text = "Synthetic zorbulosis";
    let body = |labels: Value| json!({"text": text, "onset": "2026-05-02", "sensitivity": labels});
    let found = leaks("condition", body(json!([])), body(json!(["mental_health"])), text).await?;
    assert!(
        found.is_empty(),
        "a reader without read:sensitive reads it in: {found:#?}"
    );
    Ok(())
}
