//! The one way out of the MCP server (mcp.md 9.6). Every payload a handler sends is a [`Sealed`],
//! and only an [`Egress`] seals data about a person: a tool's answer or error, a resource, the
//! resources list. The token's identity mode is applied there ([`crate::redact`]), so a tool, an
//! error path or a resource added later cannot reach the client without it.
//!
//! A tool's answer is redacted once already in the pipeline, so its budget and its text block
//! measure what the agent gets. The boundary applies the same rules again to the whole payload
//! (every envelope field, and errors), which changes nothing on an answer the pipeline redacted,
//! and renders the text block again when it did change something.
//!
//! What holds no fact about a person is sealed by name with [`Sealed::reference`]: tools/list, the
//! resource templates, the prompts and the rule pack.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use ownhealth_core::access::{self, Principal};
use ownhealth_core::{Error, Runtime};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::envelope::dumps;
use crate::redact;
use crate::resources::{ReadKind, Resource, ResourceRead};
use crate::tools;
use crate::v2_contract;

/// A payload that crossed the boundary. Its field is private: only [`Egress`] and
/// [`Sealed::reference`] make one, and every handler result is built from one (`lib.rs`).
#[derive(Debug)]
pub struct Sealed(Value);

impl Sealed {
    /// Data that holds no fact about a person (tools/list, resource templates, prompts, the rule
    /// pack): sent as it is.
    pub fn reference(v: Value) -> Sealed {
        Sealed(v)
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    /// Wrap sealed content in a frame of fixed fields (a list result and its cache hints).
    pub fn frame(self, f: impl FnOnce(Value) -> Value) -> Sealed {
        Sealed(f(self.0))
    }
}

/// Envelope fields that hold the answer's own clock or an opaque cursor: never rewritten.
const ENVELOPE_OWN: [&str; 3] = ["as_of", "generated_at", "next_cursor"];

/// The caller's identity mode, read once per request.
pub struct Egress {
    mode: String,
    /// Household names, scrubbed from untrusted text outside full mode.
    names: Vec<String>,
    /// minimal mode: each granted profile's slug and its opaque handle.
    profiles: Vec<(String, String)>,
}

impl Egress {
    pub async fn of(rt: &Runtime, principal: &Principal) -> Result<Egress, Error> {
        let mode = redact::stricter(&principal.identity_mode, None);
        if mode == "full" {
            return Ok(Egress {
                mode,
                names: Vec::new(),
                profiles: Vec::new(),
            });
        }
        let mut conn = rt.pool.acquire().await?;
        let perms = access::accessible_profiles(&mut conn, principal).await?;
        let households: BTreeSet<Uuid> = perms
            .iter()
            .map(|p| p.profile.household_id)
            .chain(principal.household_id)
            .collect();
        let mut names = Vec::new();
        for household in households {
            names.extend(tools::household_names(&mut conn, Some(household)).await?);
        }
        names.sort();
        names.dedup();
        names.sort_by_key(|n| std::cmp::Reverse(n.chars().count()));
        let profiles: Vec<(String, String)> = if mode == "minimal" {
            perms
                .iter()
                .map(|p| {
                    (
                        p.profile.slug.clone(),
                        v2_contract::minimal_profile_handle(&rt.settings.secret_key, principal, p),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Egress { mode, names, profiles })
    }

    /// The boundary for a read of shipped reference data only (the rule pack): it loads no
    /// household names or handles, so a read that holds no fact about a person needs no database.
    pub fn reference_only(principal: &Principal) -> Egress {
        Egress {
            mode: redact::stricter(&principal.identity_mode, None),
            names: Vec::new(),
            profiles: Vec::new(),
        }
    }

    fn full(&self) -> bool {
        self.mode == "full"
    }

    fn walk(&self, v: Value, as_of: NaiveDate, v2: bool) -> Value {
        redact::redact(v, &self.mode, as_of, &self.names, v2, &self.profiles)
    }

    /// An envelope: every field but its own clock and cursor, dates counted from its `as_of`.
    fn envelope(&self, env: Value, v2: bool) -> Value {
        let Value::Object(env) = env else {
            return self.walk(env, access::today(), v2);
        };
        let as_of = env
            .get("as_of")
            .and_then(Value::as_str)
            .and_then(|s| s.get(..10))
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .unwrap_or_else(access::today);
        let rest: Map<String, Value> = env
            .iter()
            .filter(|(k, _)| !ENVELOPE_OWN.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let Value::Object(mut walked) = self.walk(Value::Object(rest), as_of, v2) else {
            unreachable!("redacting an object returns an object");
        };
        // the envelope's own key order
        let mut out = Map::new();
        for (k, v) in env {
            if ENVELOPE_OWN.contains(&k.as_str()) {
                out.insert(k, v);
            } else if let Some(w) = walked.shift_remove(&k) {
                out.insert(k, w);
            }
        }
        Value::Object(out)
    }

    /// A tools/call result (`tools::execute`), its error results included.
    pub fn tool_result(&self, tool: &str, args: &Map<String, Value>, mut v: Value) -> Sealed {
        if self.full() {
            return Sealed(v);
        }
        let v2 = tools::v2_call(tools::spec(tool), args);
        let is_error = v.get("isError").and_then(Value::as_bool) == Some(true);
        let Some(before) = v.get("structuredContent").cloned() else {
            // every result carries structuredContent; anything else is walked whole
            return Sealed(self.walk(v, access::today(), v2));
        };
        let after = if is_error {
            self.walk(before.clone(), access::today(), v2)
        } else {
            self.envelope(before.clone(), v2)
        };
        if after != before {
            let text = if is_error {
                let mut m = Map::new();
                m.insert("isError".into(), Value::Bool(true));
                m.extend(after.as_object().cloned().unwrap_or_default());
                dumps(&Value::Object(m))
            } else {
                crate::text::render(&after, tool)
            };
            if let Some(block) = v.pointer_mut("/content/0").filter(|b| b["type"] == "text") {
                block["text"] = Value::String(text);
            }
            v["structuredContent"] = after;
        }
        Sealed(v)
    }

    /// The uri a read names, as the client sent it, with its profile segment
    /// (`ownhealth://profile/<id>/...`) read as the profile's handle in minimal mode. That mode
    /// opens a profile by its handle or `me` only, so a granted slug is not expected here.
    fn profile_uri(&self, uri: &str) -> String {
        let Some((id, what)) = uri
            .strip_prefix("ownhealth://profile/")
            .and_then(|rest| rest.split_once('/'))
        else {
            return uri.to_string();
        };
        match self.profiles.iter().find(|(slug, _)| slug == id) {
            Some((_, handle)) => format!("ownhealth://profile/{handle}/{what}"),
            None => uri.to_string(),
        }
    }

    /// The text a resources/read sends: `body` with the token's identity mode applied to
    /// `content`. [`crate::resources::read`] calls it before it charges the read, so the daily
    /// byte budget, the audit row and the client all count the same text.
    pub fn resource_body(&self, content: &Value, body: String, kind: ReadKind) -> String {
        if self.full() {
            return body;
        }
        let after = match kind {
            ReadKind::Reference => None,
            ReadKind::Envelope { v2, .. } => Some(self.envelope(content.clone(), v2)),
            ReadKind::Personal => Some(self.walk(content.clone(), access::today(), false)),
        };
        match after.filter(|a| a != content) {
            Some(after) => match kind {
                ReadKind::Envelope {
                    markdown: Some(tool), ..
                } => crate::text::render(&after, tool),
                _ => dumps(&after),
            },
            None => body,
        }
    }

    /// A resources/read result. Its body was sealed by [`Egress::resource_body`] inside the read.
    pub fn resource(&self, uri: &str, read: ResourceRead) -> Sealed {
        let ResourceRead { body, mime, ttl, .. } = read;
        let uri = json!(self.profile_uri(uri));
        Sealed(json!({
            "contents": [{"uri": uri, "mimeType": mime, "text": body}],
            "ttlMs": ttl,
            "cacheScope": "private",
        }))
    }

    /// The resources/list entries.
    pub fn resources(&self, items: Vec<Resource>) -> Sealed {
        let today = access::today();
        Sealed(Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Resource::Reference(v) => v,
                    Resource::Personal(v) if self.full() => v,
                    Resource::Personal(v) => self.walk(v, today, false),
                })
                .collect(),
        ))
    }
}
