//! A correction of a sensitive record keeps its label unless the person takes the label off (#638). All data is made
//! up.

#[path = "auth_support.rs"]
mod support;

use serde_json::{Value, json};
use support::{Client, Env};

type R = anyhow::Result<()>;

const BEFORE: &str = "Quixomab before";
const AFTER: &str = "Quixomab after";

/// Each kind of record with this text in it, without the field `sensitivity`.
fn bodies(text: &str) -> [(&'static str, Value); 6] {
    [
        ("condition", json!({"text": text, "onset": "2026-05-02"})),
        ("medication", json!({"name": text, "started": "2026-05-02"})),
        ("allergy", json!({"substance": text})),
        ("immunization", json!({"vaccine": text, "occurred": "2026-05-02"})),
        ("procedure", json!({"text": text, "performed": "2026-05-02"})),
        (
            "visit",
            json!({"reason_text": text, "period_start": "2026-05-02T10:00:00Z"}),
        ),
    ]
}

fn with_labels(mut body: Value, labels: Value) -> Value {
    body["sensitivity"] = labels;
    body
}

async fn write(who: &mut Client, path: &str, body: &Value) -> anyhow::Result<Value> {
    let r = who.post(path, body).await?;
    assert_eq!(r.status, 201, "{path}: {:?}", r.json);
    Ok(r.json)
}

/// Sam reads the records of Alex, but not the sensitive ones.
async fn sam_without_sensitive(env: &Env) -> anyhow::Result<Client> {
    sqlx::query("update profile_grant set role = 'viewer', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(env.user("sam"))
        .bind(env.profile("alex"))
        .bind(["read:summary", "read:records"].as_slice())
        .execute(env.pool())
        .await?;
    env.as_user(env.user("sam")).await
}

async fn list(who: &mut Client, path: &str) -> anyhow::Result<String> {
    let r = who.get(path).await?;
    assert_eq!(r.status, 200, "{path}: {:?}", r.json);
    Ok(r.json.to_string())
}

/// A null is refused, so it changes nothing: the correction after it still finds the first version current.
#[tokio::test]
async fn a_correction_without_the_field_keeps_the_label() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = sam_without_sensitive(&env).await?;
    let mut lost = Vec::new();
    for ((kind, before), (_, after)) in bodies(BEFORE).into_iter().zip(bodies(AFTER)) {
        let base = format!("/api/profiles/alex/records/{kind}");
        let old = write(&mut alex, &base, &with_labels(before, json!(["mental_health"]))).await?;
        let id = old["id"].as_str().unwrap_or_default();
        let correct = format!("{base}/{id}/correct");
        let r = alex.post(&correct, &with_labels(after.clone(), Value::Null)).await?;
        assert_eq!(r.status, 422, "{kind}: null is no list of labels: {:?}", r.json);
        let new = write(&mut alex, &correct, &after).await?;
        assert!(new.to_string().contains(AFTER), "{kind}: {new}");
        if new["detail"]["sensitivity"] != json!(["mental_health"]) {
            lost.push(format!("{kind}: stored with {}", new["detail"]["sensitivity"]));
        }
        for path in [base.clone(), format!("{base}?history=true")] {
            if list(&mut sam, &path).await?.contains("Quixomab") {
                lost.push(format!("{kind}: a reader without read:sensitive reads it in {path}"));
            }
        }
    }
    assert!(lost.is_empty(), "the label is gone: {lost:#?}");
    Ok(())
}

#[tokio::test]
async fn an_empty_list_takes_the_label_off() -> R {
    let env = Env::new(true).await?;
    let mut alex = env.as_user(env.user("alex")).await?;
    let mut sam = sam_without_sensitive(&env).await?;
    for ((kind, before), (_, after)) in bodies(BEFORE).into_iter().zip(bodies(AFTER)) {
        let base = format!("/api/profiles/alex/records/{kind}");
        let old = write(&mut alex, &base, &with_labels(before, json!(["mental_health"]))).await?;
        let id = old["id"].as_str().unwrap_or_default();
        let new = write(
            &mut alex,
            &format!("{base}/{id}/correct"),
            &with_labels(after, json!([])),
        )
        .await?;
        assert_eq!(new["detail"]["sensitivity"], json!([]), "{kind}");
        let history = list(&mut sam, &format!("{base}?history=true")).await?;
        assert!(history.contains(AFTER), "{kind}: the open version: {history}");
        assert!(!history.contains(BEFORE), "{kind}: the labelled version: {history}");
    }
    Ok(())
}
