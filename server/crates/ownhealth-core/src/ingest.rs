//! What every importer returns (`ingest/__init__.py`).

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// How the reason of a panel's part that an import left out starts.
pub const PANEL_PART: &str = "skip:component_";

/// Stored in `job.result` and shown in the import screen. Serializes as Python's `as_dict()`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ImportSummary {
    pub document_id: String,
    pub accepted: i64,
    /// Review items created.
    pub queued: i64,
    /// Duplicates.
    pub skipped: i64,
    /// Reason code -> count.
    pub reasons: BTreeMap<String, i64>,
    /// The extraction run it made, for the job to put its id on ([`crate::review::record_run_job`]). Neither stored
    /// nor shown.
    #[serde(skip)]
    pub run: Option<Uuid>,
}

impl ImportSummary {
    pub fn new(document_id: impl Into<String>) -> Self {
        ImportSummary {
            document_id: document_id.into(),
            ..Default::default()
        }
    }

    /// Count one routed fact.
    pub fn count(&mut self, result: &crate::review::RouteResult) {
        if result.state == "auto_accepted" {
            self.accepted += 1;
        } else {
            self.queued += 1;
        }
        for r in &result.reasons {
            *self.reasons.entry(r.clone()).or_default() += 1;
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Make an import's summary, as [`ImportSummary::to_value`] writes it, the one of the same import without
/// the parts of a panel it left out. What is no summary stays as it is.
pub fn without_panel_parts(summary: &mut Value) {
    let Some(reasons) = summary.get_mut("reasons").and_then(Value::as_object_mut) else {
        return;
    };
    let mut parts = 0;
    reasons.retain(|reason, n| {
        let part = reason.starts_with(PANEL_PART);
        if part {
            parts += n.as_i64().unwrap_or(0);
        }
        !part
    });
    if parts > 0
        && let Some(skipped) = summary.get_mut("skipped")
    {
        *skipped = json!(skipped.as_i64().unwrap_or(0) - parts);
    }
}
