//! An argument the tool cannot use is refused by name, with what it takes, before any write: a new
//! record missing a field it needs, a request_id that is not a UUID, dates out of order, and a
//! wearable series with no metric or an unknown one. Corrections stay partial. Synthetic data only.

mod common;

use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

async fn client(w: &World) -> anyhow::Result<Client> {
    let tok = w.tok().await?;
    w.set_limit(&tok, "rate_per_min", 1_000_000).await?;
    w.connect(&tok).await
}

fn names(e: &Value, field: &str) {
    assert_eq!(e["code"], "bad_input", "{e}");
    let message = e["message"].as_str().unwrap_or_default();
    assert!(message.contains(field), "{field}: {e}");
    let fix = e["fix"].as_str().unwrap_or_default();
    assert!(
        !fix.contains("input schema"),
        "a remedy that only points back at the schema: {e}"
    );
}

fn add(kind: &str, fields: Value) -> Value {
    json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "add", "fields": fields})
}

#[tokio::test]
async fn a_new_record_without_a_field_it_needs_is_refused_by_name() -> R {
    let w = world().await?;
    let c = client(&w).await?;
    let complete = [
        (
            "condition",
            json!({"text": "Synthetic rash", "onset": "2026-05-01"}),
            "text",
        ),
        ("medication", json!({"name": "Examplemab", "dose_text": "1 mg"}), "name"),
        (
            "allergy",
            json!({"substance": "Sampleberry", "criticality": "low"}),
            "substance",
        ),
        (
            "immunization",
            json!({"vaccine": "Synthetic vaccine", "occurred": "2026-02-01"}),
            "vaccine",
        ),
        (
            "procedure",
            json!({"text": "Synthetic procedure", "performed": "2026-02-01"}),
            "text",
        ),
    ];
    for (kind, fields, needed) in complete {
        let mut without = fields.clone();
        without.as_object_mut().map(|f| f.shift_remove(needed));
        let e = c.call("propose_change", add(kind, without)).await?.err();
        names(&e, needed);
        let ok = c.call("propose_change", add(kind, fields)).await?;
        assert!(!ok.is_error, "{kind}: {}", ok.raw);
    }
    Ok(())
}

#[tokio::test]
async fn malformed_ids_dates_and_metrics_name_the_field_and_the_form() -> R {
    let w = world().await?;
    let c = client(&w).await?;
    let bogus = "z".repeat(36);

    let e = c
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": bogus, "record_kind": "condition", "op": "add",
                   "fields": {"text": "Synthetic rash"}}),
        )
        .await?
        .err();
    names(&e, "request_id");
    assert!(e["message"].as_str().unwrap_or_default().contains("UUID"), "{e}");

    let e = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "hr_resting", "from": "2026-03-01", "to": "2026-02-01"}),
        )
        .await?
        .err();
    names(&e, "to");

    let e = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "from": "2026-02-01", "to": "2026-03-01"}),
        )
        .await?
        .err();
    names(&e, "metric");

    let e = c
        .call(
            "get_wearables",
            json!({"profile": "alex", "view": "series", "metric": "heartbeat_vibes", "from": "2026-02-01", "to": "2026-03-01"}),
        )
        .await?
        .err();
    names(&e, "metric");
    assert!(
        e["allowed"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("hr_resting"))),
        "{e}"
    );
    Ok(())
}

#[tokio::test]
async fn a_malformed_transfer_id_points_back_at_begin_import() -> R {
    let w = world().await?;
    let c = w
        .connect(&w.tok_scopes(scopes(&["read:records", "write:propose"])).await?)
        .await?;
    // as long as a UUID, so it passes the schema and reaches the tool
    let status = json!({"profile": "alex", "transfer_id": "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz"});
    let e = c.call("get_import_status", status).await?.err();
    names(&e, "transfer_id");
    let fix = e["fix"].as_str().unwrap_or_default();
    assert!(fix.contains("begin_import") && !fix.contains("random"), "{e}");
    let e = c
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": "not-a-uuid", "record_kind": "condition", "op": "add",
                   "fields": {"text": "Synthetic rash"}}),
        )
        .await?
        .err();
    names(&e, "request_id");
    assert!(e["fix"].as_str().unwrap_or_default().contains("random"), "{e}");
    Ok(())
}
