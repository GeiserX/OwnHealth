//! Synthetic mixed-category state shared by the REST and real MCP status tests.
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, retract_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

pub async fn rows(pool: &PgPool, pid: Uuid) -> anyhow::Result<Vec<String>> {
    let mut c = pool.acquire().await?;
    let mut ids = Vec::new();
    for (category, group, day, value, reason) in [
        ("survey", "survey_answer", "2026-10-22", "7953", "survey withdrawn"),
        ("activity", "pending_activity", "2026-10-23", "4321", ""),
        ("exam", "creatinine", "2026-11-06", "8.37", ""),
        ("laboratory", "old_lab", "2026-10-24", "9721", "lab withdrawn"),
    ] {
        let input = ObservationIn::from_json(json!({
            "profile_id": pid, "category": category, "printed_name": group, "printed_value": value,
            "printed_unit": "mg/dL", "unit_ucum": "mg/dL", "value_num": value, "interpretation": "H",
            "alias_group": group, "derivation_version": "test", "effective_at": format!("{day}T09:00:00Z")
        }))?;
        let mut source = SrcIn::new("manual");
        source.profile_id = Some(pid);
        source.actor_kind = "system".into();
        let mut options = CommitOptions::new("person");
        if category == "activity" {
            options.status = "provisional";
        }
        let row = commit_observation(&mut c, &input, &SrcRef::New(source), options).await?;
        if !reason.is_empty() {
            retract_observation(&mut c, row.id, reason).await?;
        }
        ids.push(row.src_id);
    }
    Ok(ids)
}

pub fn assert_hidden(text: &str, ids: &[String]) {
    for marker in [
        "7953 mg/dL",
        "survey withdrawn",
        "2026-10-22",
        "2026-10-23",
        "pending_activity",
        "8.37",
        "2026-11-06",
    ]
    .into_iter()
    .chain(ids[..3].iter().map(String::as_str))
    {
        assert!(!text.contains(marker), "{marker} in {text}");
    }
}
